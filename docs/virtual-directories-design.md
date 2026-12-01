# Agent Note 虚拟文档目录设计

- 日期：2026-11-30
- 状态：2026-11-30 源码核查时的实现前设计
- 目标仓库：[gsmlg-opt/agent-note](https://github.com/gsmlg-opt/agent-note)
- 源码基线：`main@9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d`
- 建议仓库文档位置：`docs/virtual-directories-design.md`

本文规定普通 Markdown 笔记的目录组织方式。新增表、接口、工具和行为均为设计，尚未实现。本轮完成了源码核查，没有执行代码修改、数据库迁移或运行时测试。

## 1. 设计结论

在现有笔记系统上增加一层虚拟目录，由两类数据组成：

- **目录节点**：名称、父目录、说明以及目录自身的修订号。
- **文档归属**：Note ID 所在的目录，以及归属关系自身的修订号。

正文、标签、附件和现有检索继续使用当前存储体系。目录通过稳定 ID 引用，显示路径由父子关系计算。每篇文档拥有一个主目录；标签承担跨目录分类。

目录移动和文档归档属于组织结构变更，使用独立命令与独立修订号。它们不修改笔记内容修订号、内容更新时间或向量任务。

首版交付范围包括多级目录、目录说明、动态索引、目录与文档移动、按目录检索、UI/REST/MCP 访问以及完整备份恢复。目录是 **Agent Note 实例本地的组织数据**；现有 GaoNote v1 内容同步必须保留本地归属，跨实例目录同步另行设计。

## 2. 已核查的实现边界

| 现状 | 对设计的影响 | 源码依据 |
| --- | --- | --- |
| 普通 Note 使用稳定 ID，包含正文、标签、附件、时间和修订号；没有目录模型 | 可以围绕现有 Note ID 增加组织层 | [S1] |
| 业务以 pure core、storage、pipelines、transports 分层 | 校验放在 core；事务由 pipeline 组合；REST/MCP 共用业务流程 | [S2] |
| 标题与正文检索接受允许的 Note ID 集合，随后执行 RRF 融合 | 目录与标签先形成联合过滤，再进入两路召回 | [S3] |
| embedding 完成状态比较 chunks 与 notes 的修订号 | 文档移动不能复用正文修订号，否则可能影响向量完成状态和任务处理 | [S4] |
| Immediate 写事务已有跨进程协调 | 目录防环、同名校验、归属修改复用现有事务模式 | [S5]、[S6] |
| 现有笔记备份为 JSON v2；导入新增笔记并跳过已有 UUID | 增加 v3 保存目录，保持旧包和旧笔记的兼容语义 | [S7] |
| GaoNote v1 snapshot 没有目录，并对完整 snapshot 计算 hash | 首版不把目录塞进现有内容同步消息 | [S8]、[S9] |

本设计只作用于普通 Markdown Notes。现有 Org workspace、Org 文档及其工作项层级保持独立。

## 3. 领域模型

```mermaid
erDiagram
    DIRECTORY ||--o{ DIRECTORY : contains
    DIRECTORY ||--o{ PLACEMENT : organizes
    NOTE ||--o| PLACEMENT : has

    DIRECTORY {
        uuid id
        uuid parent_id
        string name
        string description
        integer revision
    }
    PLACEMENT {
        uuid note_id
        uuid directory_id
        integer revision
        timestamp updated_at
    }
    NOTE {
        uuid id
        string title
        string content
        integer revision
    }
```

没有 PLACEMENT 行的笔记，逻辑上属于系统根目录，归属修订号为 0。图中的 NOTE 是既有内容实体。

### 3.1 目录表：`note_directories`

| 字段 | 规则 |
| --- | --- |
| `id` | 稳定 UUID，创建后不变 |
| `parent_id` | 父目录 UUID；只有系统根允许为空 |
| `name` | 展示名称，由 core 统一去除首尾空白并进行 Unicode NFC 规范化 |
| `name_key` | 同级唯一键；首版采用规范化后的名称，大小写敏感，两个后端使用一致的比较语义 |
| `description` | 可选 Markdown 目录说明，空字符串表示没有说明 |
| `revision` | 正整数，目录自身的名称、说明或父目录改变时递增 |
| `created_at`、`updated_at` | 沿用当前项目的时间表示与生成方式 |

约束与索引：

- 主键为 `id`，同级唯一约束为 `(parent_id, name_key)`。
- `parent_id` 引用同表，限制删除被引用的父目录。
- 普通目录名称不允许为空、`.`、`..`，也不允许路径分隔符和控制字符；最多 128 个 Unicode 标量值。
- 根目录深度为 0；首版最大深度为 64。移动子树必须检查“目标父目录深度 + 子树高度”，不能只检查被移动节点。
- 系统根采用固定的 `ROOT_DIRECTORY_ID`，使用保留的 nil UUID。根行由迁移创建，名称和父关系固定，禁止通过普通目录命令修改或删除。
- 所有普通目录均有非空父目录，包括顶层目录。这使顶层同名检查与其他层级使用相同的唯一约束，不依赖不同数据库对 NULL 唯一性的处理。

目录路径和面包屑由父关系动态生成。数据库不保存需要随祖先重命名批量改写的完整路径，也不以路径作为身份。

### 3.2 归属表：`note_placements`

| 字段 | 规则 |
| --- | --- |
| `note_id` | 主键；引用 `notes.id`，永久删除 Note 时级联删除这条关系 |
| `directory_id` | 非空，引用 `note_directories.id`；目录删除采用 RESTRICT |
| `revision` | 正整数，归属改变时递增 |
| `updated_at` | 最近一次归属变更时间，与笔记内容更新时间分离 |

增加 `(directory_id, note_id)` 索引，用于目录内容列表、判空和范围检索。

采用隐式根归属，降低旧数据与旧创建入口的迁移成本：

1. 没有归属行：返回根目录、`placement_revision = 0`、`placement_updated_at = null`。
2. 首次移动到普通目录：插入归属行，修订号为 1。
3. 后续移动：CAS 更新归属，修订号加 1。
4. 移回根目录：保留归属行并递增修订号，不能删除该行。否则旧的 revision 0 会再次变得有效，造成并发控制失效。
5. 移动到当前目录：在修订号校验通过后返回语义 no-op，修订号和时间均不变。

旧数据和通过旧接口新建的笔记天然属于“未归档”，无需逐条重写正文或补默认关系行。

### 3.3 三种修订号各自负责什么

| 修订号 | 管理范围 | 不受什么操作影响 |
| --- | --- | --- |
| 既有 `note.revision` | 现有正文、标签、附件和笔记生命周期变更契约 | 目录移动、重命名、文档归档 |
| `directory.revision` | 目录名称、说明、父目录 | 文档正文更新、文档移入移出 |
| `placement_revision` | 某篇文档的目录归属 | 正文更新、祖先目录改名或移动 |

不要为了减少一个 token 而复用 `note.revision`。现有 embedding dashboard 和作业判断依赖它；组织层单独版本化是更小的改动。[S4]

## 4. 目录与标签的语义

目录回答“文档放在哪里”，标签回答“文档具有哪些属性”。二者独立：

- 第一版每篇笔记只有一个主目录，不引入多父目录或快捷方式。
- `project` 等既有标签仍按原选择器语义处理，不自动从目录名称推导。
- 一个目录可包含不同标签的笔记；同一标签可横跨多个目录。
- 目录移动不更改标签，标签修改不移动文档。
- 目录是组织与查询范围，不新增权限模型。

“全部文档”是全局查询视图；“未归档”是根目录的直接笔记；普通目录是可编辑的实体。这三者在 UI 和接口中必须区分。

## 5. 命令与生命周期

| 操作 | 要求与结果 |
| --- | --- |
| 创建目录 | 指定父目录或使用系统根；校验名称和同级唯一性，返回新目录及 revision 1 |
| 修改目录说明 / 重命名 | 提供 `expected_revision`；修改目录自身，不更新后代笔记 |
| 移动目录 | 提供源目录的 `expected_revision` 和目标父目录；校验无环、深度和同级重名 |
| 移动文档 | 提供 Note ID、`expected_placement_revision` 和目标目录；只修改 placement |
| 批量移动文档 | 显式提交每个 Note ID 及其归属修订号；首版最多 100 篇，整批原子提交 |
| 在目录内新建文档 | 创建接口增加可选 `directory_id`；指定普通目录时，Note 与 placement 在同一写事务提交 |
| 删除目录 | 只允许空目录；子目录、活动笔记和回收站笔记的归属都计入非空判断 |
| 笔记进入回收站 | 保留 placement |
| 恢复笔记 | 恢复到原目录，placement 不变 |
| 永久删除笔记 / 接收同步 purge | 通过外键清理该笔记的 placement，目录保留 |

文档在回收站时仍可显式移动其归属，以便清理目录。归档命令检查 Note 实体是否存在，不能仅通过“活动笔记”查询判断存在性。

目录删除不隐式删除正文，也不自动移动整棵子树。目录非空时返回子目录数、活动笔记数和回收站笔记数，UI 引导用户先完成移动。

正文更新接口不拥有目录归属。既有 `patch_note`、`replace_note`、附件和标签操作均保留 placement；目录操作通过独立命令执行。这使旧客户端的缺省字段不会被解释为“清空目录”。

## 6. 一致性与并发控制

### 6.1 复用当前写事务

所有目录结构和归属写入统一使用 `TransactionMode::Immediate`，包含目录创建、修改、移动、删除、文档归档、指定目录的新建和目录导入。

当前 Turso 对应 `BEGIN IMMEDIATE`；PostgreSQL 通过进程内 gate 和数据库 advisory transaction lock 协调写事务。复用这一边界可以协调多个服务进程，无需新增树锁服务。[S5]、[S6]

移动目录必须按以下顺序执行：

1. 取得 Immediate 写事务。
2. 读取源目录，检查存在性、系统根限制和期望修订号。
3. 读取目标父目录，并从目标向上检查祖先链。
4. 目标为源目录或其后代时拒绝；同时检查子树移动后的深度。
5. 检查目标层级的名称冲突。
6. CAS 更新父关系及目录修订号，提交事务。

防环检查必须在取得写事务后执行。并发的“A 移入 B”和“B 移入 A”会串行验证，后者看到新结构后被拒绝。只检查请求开始时的树，或只锁源目录自身，不能保证这一点。

删除目录的判空与删除也在同一事务完成；移入文档使用同一事务模式，外键约束提供最后一道一致性保护。

### 6.2 归属 CAS

归档时读取有效归属：有行使用该行 revision，无行使用 root/revision 0。先校验期望值，再判断 no-op。首次插入和后续更新都在同一个 Immediate 事务内完成。

批量移动的目标目录必须存在，Note ID 不得重复，每个目标都必须通过 CAS。任一目标缺失或版本冲突，整批不应用。客户端重新读取状态后重算意图，不能只换成最新 token 重放旧请求。

纯归档不修改 `notes.updated_at`、`note.revision`、chunks 或 embedding jobs，不调用内容同步捕获流程。目录与归档刷新使用单独的变更通知，避免误触发内容处理。

### 6.3 错误契约

REST 与 MCP 通过同一个 pipeline 错误模型表达以下情况：

| 情况 | 建议错误码 | REST 状态 |
| --- | --- | --- |
| 名称、查询参数或修订号无效 | `invalid_directory_request` | 400 |
| Note、目录或目标父目录不存在 | `note_not_found` / `directory_not_found` | 404 |
| 目录或归属版本冲突 | `stale_directory_revision` / `stale_placement_revision` | 409 |
| 同级名称冲突 | `directory_name_conflict` | 409 |
| 形成环或超出深度 | `directory_cycle` / `directory_depth_exceeded` | 409 |
| 删除非空目录 | `directory_not_empty` | 409 |
| 修改系统根 | `protected_root_directory` | 409 |

版本冲突返回对应实体 ID、期望修订号和当前修订号。数据库忙、事务失败等沿用已有基础设施错误映射，不伪装为用户输入错误。

## 7. 读取、索引与检索

### 7.1 目录索引由查询生成

目录说明是用户维护的 Markdown；目录列表和文档列表来自实时关系查询。不要把手工维护的文档清单再次存进 `description`，也不把目录索引保存成普通 Note。

目录概览包含：目录元数据、祖先面包屑、分页后的直属子目录、分页后的直属笔记摘要，以及直属活动/回收站笔记数量。目录默认只列直接内容；递归搜索由显式选项控制。

一个组合概览响应中的元数据、列表与数量共用同一个 Snapshot，避免并发移动造成同一响应内部不一致。

目录按 `name_key`、`id` 稳定排序。笔记继续使用现有排序约定。首版不增加手动拖拽排序字段。

### 7.2 查询范围必须明确

统一引入 `DirectoryScope`：

| 范围 | 含义 |
| --- | --- |
| `all` | 所有目录中的笔记；旧调用缺省行为 |
| `unfiled` | 没有 placement，或显式 placement 指向 root 的笔记 |
| `directory` | 指定目录的笔记；`recursive=false` 为直属，`true` 包含子树 |

只有 `directory` 范围接受 `directory_id` 和 `recursive`。参数组合错误应明确拒绝，不忽略参数；未知目录返回错误，不退回全局查询。回收站过滤与目录范围正交，普通列表和搜索默认只返回活动笔记。

系统根也有明确的查询语义：`get_directory(root)` 的直属笔记与 `directory(root, recursive=false)` 均等价于 `unfiled`，必须包含没有 placement 行的旧笔记；`directory(root, recursive=true)` 等价于 `all`。不能只查询显式指向 root 的关系行，否则会漏掉尚未归档的旧数据。

列表、数量统计、搜索必须使用同一范围语义。目录和标签的交集在分页、LIMIT 以及检索 Top K 之前生效。

### 7.3 复用两路召回

目录搜索流程：

1. 解析并验证范围与标签选择器。
2. 完成查询词 embedding，避免在推理期间占用读事务。
3. 在同一 Snapshot 读事务中解析目录子树、标签条件和活动笔记，得到允许的 Note ID 集合。
4. 将该集合同时传入现有标题召回与 dense 召回。
5. 复用现有 RRF、阈值与返回上限，在同一快照内读取结果摘要及归属。

禁止先做全局 Top K，再删除其他目录的结果：这会漏掉目录内应当命中的文档。已有 `allowed_note_ids` 正好是扩展边界；Turso 标题检索的既有过滤兼容处理也应保留。[S3]

首版使用邻接表，不预先维护完整路径或闭包表。后端可采用递归查询，或在同一读快照内加载目录邻接关系后进行纯函数遍历；结果语义必须一致，不能循环访问或静默截断损坏的树。

列表和结果中的归属信息通过 JOIN 或批量读取补齐，避免每篇笔记追加一次查询。独立的 `NoteLocation` 读模型与现有内容实体组合，由 DTO 输出目录字段，避免将目录状态混入 SyncSnapshot。

## 8. REST 与 MCP 契约

以下为拟新增接口，最终名称应在实现时与现有 router/OpenAPI 统一。

| 操作 | REST | MCP |
| --- | --- | --- |
| 分页列直属子目录 | `GET /api/directories` | `list_directories` |
| 读取说明、面包屑和分页目录索引 | `GET /api/directories/{id}` | `get_directory` |
| 创建目录 | `POST /api/directories` | `create_directory` |
| 修改名称、说明或父目录 | `PATCH /api/directories/{id}` | `patch_directory` |
| 删除空目录 | `DELETE /api/directories/{id}` | `delete_directory` |
| 移动一篇或多篇文档 | `POST /api/notes/move` | `move_notes` |

具体约定：

- `list_directories` 未提供父目录时使用系统根；服务返回根目录 ID，客户端不自行构造。
- 子目录分页和文档分页分别传入 limit/offset，默认分别为 20 和 10，最大均为 1000。MCP 不自动展开整个树或返回所有正文。
- `patch_directory` 需要 `expected_revision`；省略字段表示保留，清空说明使用空字符串。移动通过 `parent_id` 表达，目标根使用明确的根 ID。
- `delete_directory` 需要 `expected_revision`，沿用项目的期望版本参数传递风格。
- `move_notes` 提供非空 entries，每项包含 Note ID 与 `expected_placement_revision`；目标目录必须显式提供，移回未归档使用根 ID。
- 列表、详情、搜索结果增加 `directory_id`、`placement_revision`；详情可返回 `placement_updated_at` 和面包屑。既有 `revision` 仍表示内容实体的修订号。
- 现有 `list_notes`、计数和 `semantic_search` 增加可选目录范围，省略时保持全局行为。
- 新建笔记增加可选 `directory_id`，省略时未归档；有指定目录时须原子完成创建与归属，不能先保存成功后再尝试移动。
- 新建时显式指定 root 与省略目录一致，均不创建 placement 行，初始 `placement_revision` 为 0；移动过的笔记再回到 root 才需要保留显式关系及其递增修订号。
- 旧内容更新请求不会解析或重置 placement；新归档命令使用独立修订号。

REST、MCP 和前端调用同一组 pipelines；不能在任一 transport 重复实现防环、名称唯一或版本判断。

## 9. 前端交互

Notes 页面增加左侧目录导航，保留现有表格和检索主体：

- 固定视图：“全部文档”“未归档”。
- 可展开的目录树，按需加载直属子目录。
- 主区域顶部：面包屑、目录名称、目录说明。
- 目录内容区：子目录入口与原有笔记表格；两种内容都有明确分页。
- 搜索栏显示当前范围，允许切换是否包含子目录，并继续组合现有标签筛选。

首版操作采用明确的菜单和目录选择器：创建子目录、编辑说明、重命名、移动目录、移动选中文档、删除空目录。拖拽移动可在后续加入，不能作为唯一可用入口。

新增文档时默认使用当前目录；在“全部文档”视图创建则默认为未归档。笔记详情可展示归属面包屑并提供移动入口。

移动选择器应隐藏或禁用明显无效的目标，服务端仍是最终校验方。版本冲突后重新加载当前关系，让用户重新确认目标，不覆盖他人的新归档结果。

旧 Notes 页面 URL 默认仍打开全部文档；目录选择用稳定 ID 写入 URL 查询状态。根目录、普通目录和全局视图不能仅靠同名文本区分。

## 10. 备份、导入与迁移

### 10.1 原生笔记备份升级为 v3

保留现有 `notes`、`label_keys` 和附件内容表示，增加：

- `directories`：全部普通目录的 ID、父 ID、名称、说明和时间，包含空目录。
- `note_placements`：现存笔记的所有显式归属行，包含回收站笔记以及显式移回 root 的行。

系统根由 v3 契约定义，并映射到目标系统根，不作为用户目录导入。动态目录索引不进包。

目录、归属和笔记元数据必须从同一个一致性快照读取。附件继续使用既有不可变存储对象和内容校验机制；文件/S3 I/O 不放进新增目录写事务中。

导出格式携带稳定身份和语义数据。CAS 修订号属于运行实例：导入新目录和显式 placement 从 revision 1 开始，无归属行仍为 0；复用的既有实体保留本地修订号。导入不是历史修订号回放，调用方需重新读取 token。

完整恢复到新库后，客户端必须丢弃旧实例的 token。归属修订号避免回根时的 ABA，适用于同一实体生命周期；永久删除后通过备份重建相同 UUID 不属于原生命周期，不能继续使用旧 token。

首版继续提供完整笔记备份。部分导出后续增加时，必须包含选中文档的归属与目录祖先闭包；子树导出还应包含子树内空目录。包外对象不代表删除，不能据此做镜像同步。

### 10.2 导入兼容与冲突

| 输入情况 | 行为 |
| --- | --- |
| v1/v2 新笔记 | 按原内容语义导入，归属为隐式 root/revision 0 |
| 任意版本中 Note UUID 已存在 | 跳过该笔记及其归属，保留目标端内容和 placement，包括回收站中的笔记 |
| v3 目录 UUID 已存在且父目录、规范化名称、说明相同 | 复用目录，保留目标时间和修订号 |
| v3 目录 UUID 已存在但语义不同 | 整包报冲突，不覆盖、不自动改父或重映射 ID |
| 不同目录 UUID 造成同级重名 | 整包报冲突，不按路径猜测身份 |
| v3 包内重复 ID、重复归属、目录环、缺失父目录或悬空 Note/目录引用 | 校验失败，不静默回退到未归档 |

v1/v2 的历史包内重复 Note ID 处理保持现有兼容行为；v3 使用更严格的包完整性校验。

静态结构先预检；目标库冲突在 Immediate 写事务中复核。新目录、Note、标签和归属在同一数据库事务提交。复用已有附件发布/校验及失败清理机制，不创建另一套附件事务流程。

返回导入统计，包括新增/复用目录、新增/跳过笔记和新增归属；不自动更新已有笔记的位置。旧导入器读到 v3 应明确拒绝不支持的版本，避免静默丢失目录。[S7]

### 10.3 数据库迁移

两个后端分别新增迁移，创建目录与归属表、外键、索引和系统根。使用实现时的下一个空闲迁移版本，不改写既有已发布迁移。

历史笔记无 placement 行，即归属未归档；无需更新正文、内容时间、内容修订号、labels 或 embedding。新数据库初始化 schema 与升级 migration 必须一致。

上线时先备份再应用迁移，随后部署同时理解新 schema 的服务端。旧 HTTP/MCP 客户端兼容与旧服务端二进制兼容是两件事：不把新旧服务端混写同一个数据库作为本设计的支持目标。数据库回退按版本化备份处理，不自动丢弃目录表。

## 11. GaoNote 同步边界

首版目录仅属于当前 Agent Note 实例。这个范围需要写入功能说明和同步设置说明，以免用户将内容同步等同于目录同步。

| 同步或本地事件 | 目录层行为 |
| --- | --- |
| 收到远端新 Note | 无 placement 行，显示为未归档 |
| 收到已有 Note 的内容更新 | 保留本地 placement |
| 远端软删除 / 恢复 | 保留 placement，按现有生命周期显示 |
| detach | 既有笔记与本地 placement 保留 |
| purge | Note 永久删除时级联清理 placement |
| 本地目录移动或文档归档 | 不修改 SyncSnapshot，不更新内容时间，不生成内容同步事件 |

现有 v1 对完整 snapshot 的 hash 和版本有约定。直接增加目录字段并期待旧端忽略，会改变这个契约。因此跨端目录同步需要单独的能力/协议协商、目录身份、归属事件与并发移动规则，本次不混入 v1。[S8]、[S9]

## 12. 与 OKF 的关系

OKF 使用文件目录表达层级，并允许每层用 `index.md` 提供目录索引。本设计补齐 Agent Note 内部的层级组织与逐层发现能力；完整 OKF 格式兼容仍属于导入导出适配层。[S10]

后续适配时，将虚拟目录映射为实际目录，将说明与动态列表生成 `index.md`，再处理文档 frontmatter、附件与相对链接。Note UUID 可以作为扩展元数据保留；OKF 的 Concept ID 仍按规范使用包内相对路径，不能将两种身份概念混为一谈。

## 13. 实现落点与步骤

| 层 | 修改范围 |
| --- | --- |
| `note-core` | 目录、归属和范围值类型；名称规范化；树校验；纯数据投影 |
| `note-storage` | 目录 repository、归属 CAS、批量归属读取、范围查询与事务契约 |
| `note-storage-turso` / `note-storage-pg` | 同语义 schema、迁移、约束、查询及事务实现 |
| `note-pipelines` | 目录 CRUD、移动、目录概览、范围过滤、创建归属、备份 v3/导入 |
| `note-server` | REST DTO、错误映射、OpenAPI 和 router |
| `note-mcp` | 新工具、既有读取/搜索工具的可选范围及目录字段 |
| `note-frontend` | 目录树、面包屑、说明、移动选择器、URL 状态和冲突展示 |
| 文档 | 在 `docs/design.md` 链接本设计；更新备份与 GaoNote 同步边界说明 |

按四个可验证阶段实施：

1. **模型与持久化**：完成两个后端迁移、系统根、归属 CAS、树约束和事务竞争验证。
2. **共享业务与接口**：完成目录命令、批量移动、范围列表/计数/搜索，以及 REST/MCP 一致性。
3. **用户交互**：接入现有 Notes 页、目录概览和移动流程，验证刷新后的 URL 状态与版本冲突。
4. **完整性与交付**：完成备份 v3、旧包导入、旧客户端及 GaoNote 兼容验证，更新文档后统一交付。

前面各阶段是实现顺序。上线可用的首版必须同时具备目录备份和兼容验证，不能把它们作为上线后的补充。

## 14. 验收标准

以下用例需要对 Turso 和 PostgreSQL 都成立，测试应覆盖真实后端事务，而非只测试内存树函数。

| 类别 | 必须验证的结果 |
| --- | --- |
| 旧数据迁移 | 旧笔记均显示为未归档，内容、修订号、时间、附件和索引未被重写 |
| 顶层与普通层级重名 | 并发创建同名目录最多成功一个；中文与 Unicode 规范化规则一致 |
| 防环 | 并发 A→B、B→A 不能同时成功；移动自身和移入后代均拒绝 |
| 深度 | 移动整棵子树后的最大深度受到校验，不只检查源节点 |
| 归属 CAS | 两个首次归档请求竞争时只成功一个；过期 token 无副作用 |
| no-op 与 ABA | 移动到当前目录不递增；移回根后旧 revision 0 不能再次成功 |
| 内容并发 | 正文更新与归档可以各自完成，两个修订号各自正确且互不清空字段 |
| embedding | 已嵌入及正在嵌入的笔记移动后不新增作业，完成状态不退化，原任务正常完成 |
| 删除竞争 | 删除目录与同时移入文档不会形成悬空关系 |
| 回收站 | 软删保留归属，恢复回原目录；含回收站引用的目录不能按空目录删除 |
| 永久删除 | 只清理对应 placement，保留其他笔记和目录 |
| 搜索范围 | 标签与目录交集在两路召回前生效；构造目录外高分结果，仍能召回目录内候选 |
| 查询一致性 | 列表、计数、搜索语义一致；并发移动期间单次快照内的范围与元数据一致 |
| 旧接口 | 未提供目录参数的旧调用继续全局查询；旧更新和替换请求保留归属 |
| GaoNote | 远端新增未归档、更新保留归属；纯归档不产生内容事件；purge 清理归属 |
| 原生备份 | 空目录、说明、回收站归属、显式 root placement 完整往返 |
| 导入冲突 | 目录冲突整包不应用；已有 Note 及 placement 保留；不因包中缺席而删除数据 |
| UI 与 MCP | 都能逐层查看说明和摘要、创建目录、移动文档、按子树检索；不自动读取全部正文 |

实现完成后执行仓库规定的 workspace 与 frontend 验证，并提供实际 PostgreSQL、Turso 集成测试结果。无法运行的环境应明确记录，不能用模拟结果代替后端一致性验收。

## 15. 来源

下列 Agent Note 链接均固定到本次核查提交，便于实施时与最新源码比较。

- [S1：普通 Note 数据模型](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-core/src/types.rs)
- [S2：架构与存储设计](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/docs/design.md)
- [S3：过滤、两路召回与 RRF](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-pipelines/src/search_notes.rs)
- [S4：embedding 状态与修订号](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-storage-pg/src/embedding_jobs.rs)
- [S4 补充：embedding 作业流程](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-pipelines/src/embedding_queue.rs)
- [S5：Turso 事务边界](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-storage-turso/src/connection.rs)
- [S6：PostgreSQL 事务协调](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-storage-pg/src/connection.rs)
- [S7：现有原生导入导出](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-pipelines/src/export.rs)
- [S8：同步数据结构](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-core/src/sync.rs)
- [S9：同步 hash、捕获与应用流程](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/crates/note-pipelines/src/sync.rs)
- [S9 补充：GaoNote 协议 v1](https://github.com/gsmlg-opt/agent-note/blob/9d18ae7ec25e0ae05b722d17024c94cdf1e3b94d/docs/sync/gaonote-protocol-v1.md)
- [S10：OKF 规范，核查时版本 0.3](https://github.com/open-knowledge-format/open-knowledge-format/blob/main/SPEC.md)
