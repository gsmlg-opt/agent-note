#!/usr/bin/env python3
"""Exercise the compiled Notes directory UI against an isolated API fixture."""

import argparse
import asyncio
from pathlib import Path
from urllib.parse import parse_qs, urlparse

from playwright.async_api import async_playwright, expect


ROOT = "00000000-0000-0000-0000-000000000000"
ALPHA = "aaaaaaaa-aaaa-4aaa-baaa-aaaaaaaaaaaa"
BETA = "bbbbbbbb-bbbb-4bbb-abbb-bbbbbbbbbbbb"
CHILD = "cccccccc-cccc-4ccc-accc-cccccccccccc"
CREATED = "dddddddd-dddd-4ddd-addd-dddddddddddd"


def directory(id, parent_id, name, description=""):
    return {
        "id": id, "parent_id": parent_id, "name": name, "description": description,
        "revision": 1, "created_at": 1, "updated_at": 1,
    }


def note(id, title, directory_id, placement_revision):
    return {
        "id": id, "title": title, "content": "A sample note.", "attachments": [],
        "labels": [["status", "ready"]], "created_at": 1, "updated_at": 1, "revision": 9,
        "directory_id": directory_id, "placement_revision": placement_revision,
        "placement_updated_at": 2 if placement_revision else None,
    }


class DirectoryApi:
    def __init__(self):
        self.directories = {
            ROOT: directory(ROOT, None, ""),
            ALPHA: directory(ALPHA, ROOT, "Alpha", "A **working** directory."),
            BETA: directory(BETA, ROOT, "Beta"),
            CHILD: directory(CHILD, ALPHA, "Child"),
        }
        self.notes = {
            "alpha-note": note("alpha-note", "Alpha note", ALPHA, 2),
            "child-note": note("child-note", "Child note", CHILD, 1),
            "root-note": note("root-note", "Unfiled note", ROOT, 0),
        }
        self.trashed = {
            "trashed-note": dict(note("trashed-note", "Trashed Alpha note", ALPHA, 4), deleted_at=3),
        }
        self.creations = []
        self.directory_updates = []
        self.searches = []
        self.list_requests = []
        self.moves = []
        self.stale_once = False
        self.unexpected = []

    def breadcrumbs(self, id):
        crumbs = []
        while id:
            current = self.directories[id]
            crumbs.append({"id": id, "name": current["name"]})
            id = current["parent_id"]
        return list(reversed(crumbs))

    def children(self, parent_id):
        return sorted((entry for entry in self.directories.values() if
                       entry["parent_id"] == parent_id), key=lambda entry: entry["name"])

    def scoped_notes(self, params):
        scope = params.get("scope", "all")
        directory_id = ROOT if scope == "unfiled" else params.get("directory_id")
        recursive = params.get("recursive", False)
        return [entry for entry in self.notes.values() if scope == "all"
                or entry["directory_id"] == directory_id
                or (recursive and directory_id in {
                    crumb["id"] for crumb in self.breadcrumbs(entry["directory_id"])
                })]

    async def handle(self, route):
        request = route.request
        url = urlparse(request.url)
        params = {key: values[0] for key, values in parse_qs(url.query).items()}
        path = url.path
        method = request.method
        status = 200
        match method, path.split("/"):
            case "GET", ["", "api", "directories"]:
                parent_id = params.get("parent_id", ROOT)
                children = self.children(parent_id)
                offset = int(params.get("offset", 0))
                limit = int(params.get("limit", 20))
                result = {"directories": children[offset:offset + limit],
                          "total": len(children), "root_directory_id": ROOT}
            case "GET", ["", "api", "directories", id]:
                children = self.children(id)
                offset = int(params.get("directory_offset", 0))
                limit = int(params.get("directory_limit", 20))
                notes = self.scoped_notes({"scope": "directory", "directory_id": id})
                note_offset = int(params.get("note_offset", 0))
                note_limit = int(params.get("note_limit", 10))
                result = {
                    "directory": self.directories[id], "breadcrumbs": self.breadcrumbs(id),
                    "directories": children[offset:offset + limit], "directory_total": len(children),
                    "notes": notes[note_offset:note_offset + note_limit], "active_note_count": len(notes),
                    "trashed_note_count": sum(note["directory_id"] == id for note in self.trashed.values()),
                    "root_directory_id": ROOT,
                }
            case "POST", ["", "api", "directories"]:
                payload = request.post_data_json
                self.creations.append(payload)
                result = directory(CREATED, payload.get("parent_id", ROOT),
                                   payload["name"], payload["description"])
                self.directories[CREATED] = result
                status = 201
            case "PATCH", ["", "api", "directories", id]:
                payload = request.post_data_json
                self.directory_updates.append((id, payload))
                result = self.directories[id]
                assert result["revision"] == payload["expected_revision"]
                result.update({key: value for key, value in payload.items() if key != "expected_revision"})
                result["revision"] += 1
            case "DELETE", ["", "api", "directories", id]:
                assert self.directories[id]["revision"] == int(params["expected_revision"])
                assert not self.children(id)
                del self.directories[id]
                await route.fulfill(status=204)
                return
            case "GET", ["", "api", "notes"]:
                self.list_requests.append((path, params))
                offset = int(params.get("offset", 0))
                limit = int(params.get("limit", 10))
                result = self.scoped_notes(params)[offset:offset + limit]
            case "GET", ["", "api", "notes", "count"]:
                self.list_requests.append((path, params))
                result = {"total": len(self.scoped_notes(params))}
            case "POST", ["", "api", "notes", "search"]:
                payload = request.post_data_json
                self.searches.append(payload)
                result = [dict(entry, score=0.04) for entry in self.scoped_notes(payload)]
            case "POST", ["", "api", "notes", "move"]:
                payload = request.post_data_json
                self.moves.append(payload)
                target = payload["directory_id"]
                entries = payload["entries"]
                candidates = self.notes | self.trashed
                if self.stale_once:
                    self.stale_once = False
                    candidates[entries[0]["note_id"]]["placement_revision"] += 1
                for entry in entries:
                    current = candidates[entry["note_id"]]
                    if current["placement_revision"] != entry["expected_placement_revision"]:
                        await route.fulfill(status=409, json={
                            "code": "stale_placement_revision", "message": "Placement revision changed.",
                            "details": {"note_id": entry["note_id"]},
                        })
                        return
                for entry in entries:
                    current = candidates[entry["note_id"]]
                    current.update(directory_id=target, placement_updated_at=3,
                                   placement_revision=current["placement_revision"] + 1)
                result = {"entries": []}
            case "POST", ["", "api", "notes"]:
                payload = request.post_data_json
                self.creations.append(payload)
                result = note("new-note", payload["title"], payload.get("directory_id", ROOT), 1)
                self.notes["new-note"] = result
                status = 201
            case "GET", ["", "api", "notes", id]:
                entry = self.notes[id]
                result = dict(entry, breadcrumbs=self.breadcrumbs(entry["directory_id"]))
            case "GET", ["", "api", "labels"]:
                result = [{"key": "status", "value_type": "text", "description": ""}]
            case "GET", ["", "api", "trash"]:
                result = [entry for entry in self.trashed.values()
                          if params.get("scope", "all") == "all"
                          or entry["directory_id"] == params.get("directory_id")]
            case "GET", ["", "api", "export", "capabilities"]:
                result = {"markdown": True, "pdf": False}
            case _:
                self.unexpected.append((method, path, params))
                await route.abort()
                return
        await route.fulfill(status=status, json=result)


async def select_move_target(page, button, target, dialog_name):
    await button.click()
    dialog = page.get_by_role("dialog", name=dialog_name, exact=True)
    if target != "Unfiled":
        await dialog.get_by_role("button", name=target, exact=True).click()
    await dialog.get_by_role("button", name="Move here").click()
    await expect(dialog).to_have_count(0)


async def check_directories(page, api, base_url, output):
    await page.goto(f"{base_url}/notes")
    sidebar = page.get_by_role("navigation", name="Note directories")
    await expect(sidebar.get_by_role("button", name="All notes")).to_have_attribute("aria-current", "location")
    await sidebar.get_by_role("button", name="Unfiled", exact=True).click()
    await expect(page.get_by_role("link", name="Unfiled note")).to_be_visible()
    await expect(page.get_by_role("link", name="Alpha note")).to_have_count(0)

    await sidebar.get_by_role("button", name="Expand Alpha").click()
    await expect(sidebar.get_by_role("button", name="Child", exact=True)).to_be_visible()
    await sidebar.get_by_role("button", name="Alpha", exact=True).click()
    await expect(page.get_by_role("heading", name="Alpha", exact=True)).to_be_visible()
    await expect(page.locator(".directory-description strong", has_text="working")).to_be_visible()
    await expect(page.get_by_role("link", name="Alpha note")).to_be_visible()
    await expect(page.get_by_role("link", name="Child note")).to_have_count(0)
    assert all(params.get("directory_id") != ALPHA for _, params in api.list_requests)
    await page.screenshot(path=str(output / "directories-desktop.png"), full_page=True)
    main = page.get_by_role("main")
    assert await main.evaluate(
        "element => element.getBoundingClientRect().width === document.documentElement.clientWidth"
    )
    brand = page.get_by_role("banner").get_by_role("link", name="Agent Note", exact=True)
    await expect(brand).to_be_visible()
    assert (await brand.bounding_box())["x"] < 32
    grid = page.get_by_role("region", name="Data rows")
    await expect(grid.get_by_role("columnheader", name="Title")).to_be_visible()
    await expect(grid.get_by_role("columnheader", name="Score")).to_have_count(0)
    assert await grid.evaluate("element => element.scrollWidth === element.clientWidth")
    row = grid.get_by_role("row").filter(has=page.get_by_role("link", name="Alpha note"))
    await expect(row.get_by_role("link", name="Edit")).to_be_visible()
    label = row.get_by_role("button", name="Filter by status: ready")
    tooltip = row.locator('[role="tooltip"]')
    await expect(tooltip).to_have_attribute("popover", "hint")
    await expect(tooltip).to_be_hidden()
    await expect(label).to_have_attribute("type", "button")
    await label.hover()
    await expect(tooltip).to_be_visible()
    await expect(tooltip).to_contain_text("status")
    await label.click()
    active_label = page.get_by_role("button", name="Remove label filter", exact=False)
    await expect(active_label).to_be_visible()
    await active_label.click()
    await row.get_by_role("checkbox").check()
    await expect(page.get_by_text("1 selected", exact=True)).to_be_visible()
    await row.get_by_role("checkbox").uncheck()
    await expect(page.get_by_text("0 selected", exact=True)).to_be_visible()

    await page.get_by_role("button", name="New subdirectory").click()
    dialog = page.get_by_role("dialog", name="Create directory")
    await dialog.get_by_label("Directory name").fill("New child")
    await dialog.get_by_label("Description (Markdown)").fill("A new directory")
    await dialog.get_by_role("button", name="Create directory").click()
    await expect(dialog).to_have_count(0)
    await expect(page.get_by_role("list", name="Subdirectories").get_by_text("New child")).to_be_visible()
    assert api.creations == [{"parent_id": ALPHA, "name": "New child", "description": "A new directory"}]

    await page.get_by_role("list", name="Subdirectories").get_by_role("button", name="New child").click()
    await page.get_by_text("Manage directory", exact=True).click()
    await page.get_by_role("button", name="Rename or edit description").click()
    dialog = page.get_by_role("dialog", name="Edit directory")
    await dialog.get_by_label("Directory name").fill("Renamed child")
    await dialog.get_by_label("Description (Markdown)").fill("An updated directory")
    await dialog.get_by_role("button", name="Save changes").click()
    await expect(page.get_by_role("heading", name="Renamed child", exact=True)).to_be_visible()
    assert api.directory_updates[-1] == (CREATED, {
        "expected_revision": 1, "name": "Renamed child", "description": "An updated directory",
    })

    await page.get_by_text("Manage directory", exact=True).click()
    await page.get_by_role("button", name="Move directory", exact=True).click()
    dialog = page.get_by_role("dialog", name="Move directory")
    await dialog.get_by_role("button", name="Alpha", exact=True).click()
    await expect(dialog.get_by_role("button", name="Child", exact=True)).to_be_visible()
    await expect(dialog.get_by_role("button", name="Renamed child", exact=True)).to_have_count(0)
    await expect(dialog.get_by_role("button", name="Move here", exact=True)).to_be_disabled()
    await dialog.get_by_role("button", name="Unfiled (root)", exact=True).click()
    await dialog.get_by_role("button", name="Beta", exact=True).click()
    await dialog.get_by_role("button", name="Move here", exact=True).click()
    await expect(page.get_by_role("navigation", name="Directory path").get_by_text("Beta")).to_be_visible()
    assert api.directory_updates[-1] == (CREATED, {"expected_revision": 2, "parent_id": BETA})

    await page.get_by_text("Manage directory", exact=True).click()
    await page.get_by_role("button", name="Delete directory", exact=True).click()
    dialog = page.get_by_role("dialog", name="Delete directory")
    await dialog.get_by_role("button", name="Delete directory", exact=True).click()
    await expect(sidebar.get_by_role("button", name="All notes")).to_have_attribute("aria-current", "location")
    assert CREATED not in api.directories

    await sidebar.get_by_role("button", name="Alpha", exact=True).click()
    await expect(page.get_by_role("heading", name="Alpha", exact=True)).to_be_visible()

    await page.get_by_role("link", name="New note", exact=True).last.click()
    await page.get_by_label("Title", exact=True).fill("Filed at creation")
    await page.get_by_role("textbox", name="Markdown source", exact=True).fill("A new note")
    await page.get_by_role("button", name="Save note", exact=True).click()
    await expect(page.get_by_role("link", name="Filed at creation")).to_be_visible()
    assert api.creations[1]["directory_id"] == ALPHA
    assert parse_qs(urlparse(page.url).query)["directory_id"] == [ALPHA]

    await page.goto(f"{base_url}/notes?scope=directory&directory_id={ALPHA}&labels=status%3Dready")
    await expect(page.get_by_role("heading", name="Alpha", exact=True)).to_be_visible()
    await page.get_by_label("Include subdirectories").check()
    await page.get_by_placeholder("Retrieve by title or content").fill("sample")
    await page.get_by_role("button", name="Retrieve", exact=True).click()
    await expect(page.get_by_role("link", name="Child note")).to_be_visible()
    await expect(grid.get_by_role("columnheader", name="Score")).to_be_visible()
    assert api.searches[-1] == {"query": "sample", "limit": 20, "label": "status=ready",
                               "scope": "directory", "directory_id": ALPHA, "recursive": True}

    await page.reload()
    await expect(page.get_by_label("Include subdirectories")).to_be_checked()
    await expect(page.get_by_role("link", name="Child note")).to_be_visible()
    child_row = grid.get_by_role("row").filter(has=page.get_by_role("link", name="Child note"))
    await child_row.get_by_role("checkbox").check()
    select_page = grid.get_by_role("checkbox", name="Select current page")
    await expect(select_page).to_have_js_property("indeterminate", True)
    await select_page.check()
    await expect(page.get_by_text("3 selected", exact=True)).to_be_visible()
    api.stale_once = True
    await select_move_target(page, page.get_by_role("button", name="Move selected"), "Beta", "Move 3 notes")
    await expect(page.get_by_text("The directory or note placement changed.", exact=False)).to_be_visible()
    await expect(page.get_by_role("button", name="Move selected")).to_be_disabled()
    assert len(api.moves) == 1
    assert api.notes["child-note"]["directory_id"] == CHILD
    await grid.get_by_role("checkbox", name="Select current page").check()
    await select_move_target(page, page.get_by_role("button", name="Move selected"), "Beta", "Move 3 notes")
    await expect(page.get_by_text("Selected notes moved.")).to_be_visible()
    assert len(api.moves) == 2
    assert api.moves[1]["entries"][0]["expected_placement_revision"] == 3
    assert api.notes["child-note"]["directory_id"] == BETA

    await page.goto(f"{base_url}/notes/child-note/show")
    await expect(page.get_by_role("navigation", name="Note directory").get_by_role("link", name="Beta")).to_be_visible()
    await select_move_target(page, page.get_by_role("button", name="Move note", exact=True), "Unfiled", "Move note")
    await expect(page.get_by_text("Note moved.")).to_be_visible()
    await expect(page.get_by_role("navigation", name="Note directory").get_by_role("link", name="Unfiled")).to_be_visible()
    assert api.notes["child-note"]["directory_id"] == ROOT
    assert api.notes["child-note"]["revision"] == 9

    await page.goto(f"{base_url}/notes?scope=directory&directory_id={ALPHA}")
    await page.get_by_role("link", name="View in Trash", exact=True).click()
    assert parse_qs(urlparse(page.url).query)["directory_id"] == [ALPHA]
    await expect(page.get_by_text("Trashed Alpha note", exact=True)).to_be_visible()
    await page.get_by_role("checkbox", name="Select all trashed notes").check()
    await select_move_target(page, page.get_by_role("button", name="Move selected"), "Beta", "Move note")
    await expect(page.get_by_text("Trash is empty.")).to_be_visible()
    assert api.moves[-1] == {"directory_id": BETA, "entries": [
        {"note_id": "trashed-note", "expected_placement_revision": 4},
    ]}
    assert api.trashed["trashed-note"]["deleted_at"] == 3

    await page.set_viewport_size({"width": 390, "height": 844})
    await page.goto(f"{base_url}/notes?scope=directory&directory_id={BETA}")
    await expect(page.get_by_role("heading", name="Beta", exact=True)).to_be_visible()
    await expect(grid.get_by_role("columnheader", name="Title")).to_be_visible()
    assert await grid.evaluate("element => element.scrollWidth > element.clientWidth")
    assert await page.evaluate("document.documentElement.scrollWidth === innerWidth")
    await page.screenshot(path=str(output / "directories-mobile.png"), full_page=True)


async def check_grid_pagination(page, api, base_url):
    api.notes.update({
        f"extra-{index}": note(f"extra-{index}", f"Extra note {index}", ROOT, 0)
        for index in range(1, 12)
    })
    await page.set_viewport_size({"width": 1600, "height": 900})
    await page.goto(f"{base_url}/notes?scope=unfiled")
    grid = page.get_by_role("region", name="Data rows")
    await expect(grid.locator("tbody tr")).to_have_count(10)
    await grid.get_by_role("checkbox", name="Select current page").check()
    await expect(page.get_by_text("10 selected", exact=True)).to_be_visible()

    await page.get_by_role("button", name="Next page").click()
    await expect(grid.get_by_role("link", name="Extra note 11", exact=True)).to_be_visible()
    await expect(grid.locator("tbody tr")).to_have_count(3)
    await expect(page.get_by_text("0 selected", exact=True)).to_be_visible()
    assert parse_qs(urlparse(page.url).query)["current"] == ["2"]
    assert any(params.get("offset") == "10" for _, params in api.list_requests)


async def main(args):
    assert urlparse(args.base_url).hostname in {"127.0.0.1", "localhost", "::1"}
    args.output.mkdir(parents=True, exist_ok=True)
    async with async_playwright() as playwright:
        launch = {"executable_path": args.executable} if args.executable else {}
        browser = await playwright.chromium.launch(headless=True, **launch)
        try:
            api = DirectoryApi()
            page = await browser.new_page(viewport={"width": 1600, "height": 900})
            errors = []
            page.on("pageerror", lambda error: errors.append(str(error)))
            await page.route("**/api/**", api.handle)
            try:
                await check_directories(page, api, args.base_url.rstrip("/"), args.output)
                await check_grid_pagination(page, api, args.base_url.rstrip("/"))
                assert not api.unexpected, api.unexpected
                assert not errors, errors
            except Exception:
                await page.screenshot(path=str(args.output / "directories-failure.png"), full_page=True)
                raise
        finally:
            await browser.close()
    print("PASS: directory workflows, scoped search and Trash, and DataGrid layout, selection, and pagination")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-url", default="http://127.0.0.1:6221")
    parser.add_argument("--executable")
    parser.add_argument("--output", type=Path, default=Path("/tmp/agent-note-directories-browser"))
    asyncio.run(main(parser.parse_args()))
