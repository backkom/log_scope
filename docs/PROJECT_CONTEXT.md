# 项目上下文

最后更新：2027-01-01

本文档是 `log_scope` 的长期项目记忆。后续 AI agent 和开发者在做项目决策前应先阅读本文档；当需求、架构、取舍或实现细节发生变化时，必须同步更新本文档。

分阶段实现计划见 [IMPLEMENTATION_PLAN.md](IMPLEMENTATION_PLAN.md)。后续实现应优先按该计划拆分小步交付，并在实际约束变化时同步更新计划和本文档。

## 产品目标

构建一个面向 Windows 和 macOS 的高性能、只读 log 可视化桌面工具。

该工具不是通用文本编辑器，而是专注于大文件和实时数据流的 log viewer。它需要提供快速导航、查找、语义标记展示，以及右侧 minimap/micromap 风格的全局概览。

常规运行目标数据规模：50-100 MB 文本文档或实时 log 流。

应用图标应保持简洁，体现 log viewer 的工具属性：核心视觉元素为 log 文档/日志行和放大镜；图标背景使用透明底，避免做成不透明纯色块。

## 数据来源

应用支持三类数据输入。

1. 文件 tail 模式
   - 打开用户选择的文件。
   - 像 `tail -f` 一样监控文件追加内容。
   - 增量展示新写入的行，避免每次重新加载整个文件。

2. Socket 模式
   - 连接目标 IP 和端口。
   - 使用本项目定义的协议接收数据。
   - 协议由本项目设计，不继承 CudaText 的模型。

3. HTTP 日志服务器模式
   - 通过工具栏按钮或 File 菜单打开“HTTP 日志服务器”弹窗，设置并保存日志服务器 URL 到 `state-v1.json`（`httpServerUrl` 与 `recentHttpServers`）。
   - HTTP 日志和自动更新共用 Rustls 的 `ring` provider。应用入口在构造 HTTP 客户端前注册它，满足 `reqwest` 的 `rustls-no-provider` 配置。
   - 前端通过 Rust command `fetch_http_service_logs` 请求服务端 `GET /api/service_logs/recent`，支持按 Project 二级标签、Package 三级标签以及 `rid`、`rolename`、`udid` 过滤（含历史条件记录与有过滤条件时 5 秒自动刷新），列表展示包含平台图标、上下文（`rid` / 角色 / 服务器地址）、文件大小与保护状态。
   - HTTP 弹窗提供「服务日志」和「收藏」标签页。行首星标切换收藏，按规范化服务器 URL 与日志 ID 去重，收藏的服务器地址与列表元数据存入 WebView 本地存储。收藏不受查询条件限制，单击条目连接原服务器打开日志。
   - 「按 ID 查询」使用当前服务器的 `GET /api/service_logs/{log_id}/meta` 精确查询，支持手动输入或从原生剪贴板粘贴并立即查询。结果可打开或收藏。
   - 各日志列表支持通过原生剪贴板复制日志 ID、UDID，以及每条上下文中的 RID 和角色名，成功提示保留 2 秒。
   - HTTP 弹窗尺寸随窗口可用空间设定，切换标签页时保持一致。日志行采用约 29 px 的单行布局，长字段截断并支持悬停查看全文，同一日志的多条上下文可在单元格内横向滚动。
   - 用户选择日志并确认后立即打开标签页，Rust command `open_http_log` 创建临时缓存文件（`std::env::temp_dir()/log_scope/http/`）并异步流式下载初始日志，同时复用 `LogSession` 虚拟化展示、Marker 解析、查找和 follow tail。
   - 服务端（`qq-bot-notifier`）新增 `GET /api/service_logs/{log_id}/meta` 返回实际文件大小，并在 `GET /api/service_logs/{log_id}/download?offset=<bytes>` 支持按字节偏移增量拉取（未变化返回 `204`，截断返回 `X-Log-Truncated: 1`）。
   - 激活且未暂停的 HTTP 标签通过 `refresh_log_file` 增量同步服务端追加字节；非活跃或已暂停的 HTTP 标签通过 `get_log_source_changes` 每 1.5 秒查询 `/meta` 检查远程文件大小变化，展示标签页更新提示点，切回或恢复后再同步内容。关闭标签页或退出应用时取消下载并清理临时文件。

应用需要记住历史数据来源：

- 最近打开的文件路径。
- 最近连接过的 IP/端口组合。
- 最近使用的 HTTP 日志服务器 URL（`httpServerUrl` 与 `recentHttpServers`，最多保留 10 条）。
- 最近 socket 连接记录的展示名需要尽量与“连接 Socket”发现列表一致，优先显示 `hostname · ip:port`；若缺少 hostname，则至少显示 `ip:port`。
- `lastSource` 恢复 socket 时也要保留 `hostname`；不能因为自动重连时只拿到 `host/port` 就把 recent 记录里已有的 hostname 覆盖成空。
- 后续可按需要保存每个数据源的展示、搜索、过滤状态。

## 主界面要求

应用启动后，用户可以从历史记录中选择数据来源，或创建新的数据来源。选择后进入主视图。

主视图采用上下+左右的全局布局结构：

顶部工具栏与菜单栏：
- 原生 `File` 菜单提供 `Open...`、`Connect Socket`、`Open from HTTP Server...`、`Open Recent` 与 `Save As...`（`CmdOrCtrl+Shift+S`）。`Save As...` 通过系统保存对话框选择目标路径，并调用 Rust command `save_log_session_as(sessionId, destinationPath)` 在后台线程直接复制当前激活标签对应的数据源文件（支持本地文件、Socket 临时日志与 HTTP 缓存日志，不将大文件读入内存；若目标与源路径相同则跳过覆盖）。
- 前端界面专注于暗色风格（移除 Light 配色），原生窗口标题栏与菜单栏保留系统默认外观；内置多套 Dark 配色方案（`monokai` 暗榄灰、`nord` 极夜蓝、`dracula` 暮夜紫、`forest` 松翠绿、`obsidian` 黑曜琥珀），在工具栏尾部提供配色切换按钮循环切换并持久化保存（与主 Viewer、Canvas Minimap 及弹窗共享主题 token），同时提供打开文件/连接 Socket/HTTP 日志服务器、暂停/恢复更新（仅作用于当前标签）、显示/隐藏左侧数据源栏、显示/隐藏顶部和右侧 Minimap，以及尾部的标记规则配置入口。标签页签取消激活态顶部亮边，未选中标签保留清晰边框以区分边界。

底部状态栏：
- 全局固定在应用底部，不参与 viewer 高度计算，集中展示文件大小、总行数、索引耗时、查找耗时和 marker 总数；当前路径只显示在桌面窗口标题中。
- Rust 侧对打开文件路径执行 `fs::canonicalize` 后会剥离安全可回退的 Windows `\\?\` / `\\?\UNC\` 扩展路径前缀（通过二次 `fs::canonicalize` 验证指向同一文件），并在加载 `state-v1.json` 时同步清理遗留的 `\\?\` 前缀。
- 尾部提供日志着色三态图标按钮（完整着色、仅 severity、关闭）以及 跟随 Tail/阅读锁定 切换按钮。

中间主工作区分为左、中、右：

左侧（侧边栏信息面板）：
- 默认不显示，且显示风格已统一为与主 Viewer 相同的暗色系，可通过顶部工具栏的图标切换显示/隐藏。
- 内部专注于 Marker 浏览与导航，从上到下依次为：
  1. 搜索输入框：对 marker 的 title、messageName、kind 做大小写不敏感子串过滤。
     - 搜索框右侧显示当前 session 中去重后的 Shader 变体缺失日志数；点击后使用既有 Rust 原生剪贴板 command 复制全部条目，并显示短时成功提示。
     - Shader 变体缺失日志按单行同时包含 `Shader`、`subshader`、`pass`、`stage <类型>: variant`、`not found.` 识别；阶段类型不限定为 `all`，例如 `pixel` 也应支持。去重键使用移除 `HH:MM:SS\t` 前缀后的正文，因此只有时间戳不同的日志视为同一条。复制时保留首次出现的原始行，按首次出现顺序用换行符连接。
  2. 类型过滤器：按 marker kind 多选过滤（按钮组，kind 仅一种时不显示）。
  3. Marker 列表：按 startLine 升序排列（越新越靠下），可滚动；点击条目触发右侧 viewer 跳转并加载 payload 详情。过滤只影响列表本身，不影响 minimap。
  4. Marker 详情区：选中 marker 后展示其类型、方向、行号、解析状态；如 payload 为合法 JSON，则通过 JSON Tree View 折叠展示，否则显示原始载荷。
- 键盘上下方向键属于整个 app 的全局快捷键，无论左侧面板是否显示：可在过滤后的 marker 列表中导航当前选中项；到达首项或末项后停止，不做循环跳转。若焦点在输入框、下拉框或其它可编辑控件内，则仍保留控件自身的方向键行为。使用方向键切换时不强制展开左侧面板，避免打断阅读；右侧 minimap 选中 marker 时，如列表中存在该 marker 也会同步滚动到对应条目。
- Marker kind 过滤按钮的开关状态属于用户显式选择；tail/append 刷新时只能为“首次出现的新 kind”默认开启，不能把用户已关闭的 kind 自动重新打开。
- 不放任何全局的查找、定位操作入口；查找、行号跳转等全局 viewer 操作均通过快捷键、覆盖浮层和 viewer 内部交互触发。
- Marker 详情区标题右侧使用图标按钮；点击后应复制该 marker 在原始日志中的完整文本切片，而不是仅复制 title 或仅复制解析后的 body 预览。
- Marker 全文复制应由 Tauri/Rust 原生侧写入系统剪贴板，不依赖浏览器 `navigator.clipboard`，避免异步取全文后丢失用户手势而触发 `NotAllowedError`。
- Marker 复制语义：
- 若 marker payload 已解析为 JSON，则复制格式化后的 JSON。
- 若 marker 为 `Send/Receive Message`，则复制转换后的 JSON，至少包含 `direction`、`messageId`、`messageName`、`lineTime`、`startLine/endLine`、`parseStatus` 和 `payload`。
- 其它无法解析为 JSON 的 marker，复制其原始日志文本切片。
中部（Viewer 核心区）：
- 以只读文本编辑器风格展示 log。
- 显示行号。
- 无打开数据源时在空状态居中展示快捷入口（打开本地文件、连接 Socket、HTTP 服务器及快捷键提示），同时继续支持拖拽文件打开；空状态显示期间不渲染背后的侧边栏、空标签栏与顶部/右侧 Minimap 视图，且空状态容器位置固定、不响应鼠标滚轮滚动。
- 支持查找、定位和跳转。
- 行号跳转通过 `^+G`（Control+G）触发居中覆盖浮层；回车只结束输入并把焦点交还给 viewer。
- 查找浮层中按回车执行查找后，应把 DOM 焦点交还给 viewer，使后续 `F3` 可继续触发查找下一个。
- 能在大文件和实时流场景下高效滚动，不暴露编辑等工作流。

右侧：

- minimap/micromap 分为两层：log 上方的置顶全局 marker 条横向展示整个 log 的 marker 分布；右侧 minimap 类似代码编辑器 minimap，纵向展示当前 8 个视口范围内的 marker 分布并承载视口滑块交互。
- 不展示原始文本内容。
- 展示从 log 中提炼出的语义信息。
- 某些带特殊标记的行可以解析出 JSON 数据。
- 这些特殊行应以不同颜色的符号展示，例如小圆点。
- minimap 不显示网格底纹；顶部全局 marker 条和右侧 minimap 与其它视图之间保留清晰分隔线。
- 顶部全局 marker 条和右侧 minimap 都需要显示当前视口对应的半透明矩形。顶部矩形需要红色线框以增强可见性，宽度由当前视口行数决定，视口越高则覆盖的 log 行数越多、矩形越宽；右侧矩形保持无边线。
- 右侧 minimap 的视口矩形高度固定为 minimap 可见高度的 1/8，因此右侧 minimap 当前展示范围为 8 个当前视口高度的 log 区间。矩形贴边绘制、无外边距；矩形在该区间顶部时其上边与滑动轨道上边对齐，在该区间底部时其下边与滑动轨道下边对齐。
- 按住右侧 minimap 视口矩形拖动时，行为必须等同于拖动全文件滚动条滑块：矩形 top 在整个轨道中的比例映射到整个 log 的可滚动范围；手动滚动 viewer 时，矩形位置必须按同一比例同步更新。
- 在右侧 minimap 视口矩形内点击不改变视口；点击矩形上方让 viewer 向上移动一个当前视口范围，点击矩形下方让 viewer 向下移动一个当前视口范围。
- 右侧 minimap 内 marker 的纵向位置必须按该 8 个视口的当前展示范围连续计算，而不是按整个 log 或固定块计算；拖动滑块时 marker 位置要随视口变化同步更新。顶部全局 marker 条继续负责展示整个 log 的全局 marker 分布。
- 点击顶部全局 marker 条或右侧 minimap 中的 marker 时，统一选中 marker、加载 payload，并将该 marker 起始行居中到 viewer；此时右侧 minimap 不再额外执行翻页或拖动响应。
- 点击语义小圆点后，以 JSON viewer 展示对应解析数据。

## 架构决策

### 多数据源标签页（首版已实现）

- 单窗口可混合打开本地文件和 TCP socket，标签数量不设固定上限；每个标签是统一组件，主体和右侧关闭区属于同一标签表面；可拖动调整标签顺序。标签超出可见宽度时，标签栏右侧显示左右滚动按钮。按规范化文件路径或 host/port 去重，文件对话框和拖放支持批量打开。启动时不恢复运行期标签或自动连接 socket。
- 前端只有一个 Viewer。各标签保存滚动位置、横向位置、跟随/暂停、搜索词和选项、Marker 过滤和选中 ID；行缓存、Canvas、搜索结果和 payload 只属于当前 Viewer。普通标签切换会卸载上一源索引并按需加载目标源；暂停的非活跃标签保留索引以冻结阅读内容，当前尚无索引 LRU 或总内存预算。
- 只有激活且未暂停的标签刷新正文、行索引和 Marker。非活跃文件及暂停中的活跃文件每 1.5 秒批量检查大小与修改时间；Socket 在完整 frame 写入并 flush 后发送变更事件，最多每 100 毫秒一次。连接状态事件带递增版本，避免迟到事件覆盖较新状态。标签收到变化后显示提示；切入后，刷新和可见行读取完成且源没有再次变化才清除提示，暂停期间保留提示。
- 文件先注册为轻量 session，激活时才建索引。通常只保留活跃 session 的索引；Socket reader 在后台继续接收并追加到唯一临时日志。最多同时连接 4 个 Socket；临时日志单源上限 256 MiB、全局上限 1 GiB，达到限额后在完整 frame 边界停止接收并保留现有内容。
- 显式关闭 session 会移除索引；关闭 Socket 会 shutdown reader 并异步删除临时文件，应用退出时也请求关闭和清理。远端断开后保留已收日志，可手动重连；达到存储限额的 session 不允许重连。
- 右键点击标签页（含 macOS Ctrl+Click）弹出跟随当前暗色主题 token 的上下文菜单，且不切换当前激活标签；本地文件标签支持通过既有 Rust command `copy_text_to_clipboard` 将实际文件名（非去重后缀）或完整文件路径（去除 Windows `\\?\` / `\\?\UNC\` 前缀）复制到系统剪贴板并显示短时悬浮提示；Socket / HTTP 等非本地文件标签的上述文件复制项保持禁用状态。
- 详细接口、交互边界和待完成的双平台验证见 [多数据源标签页实施计划](IMPLEMENTATION_PLAN.md#阶段-9多数据源标签页)。

当前采用：

- Tauri：桌面应用壳和跨平台打包。
- Rust core：数据接入、解析、索引、搜索和持久化。
- 自研虚拟化 viewer：负责 log 文本展示。
- Canvas/WebGL/轻量 DOM：用于 minimap/micromap 展示；当 marker 密度变高时优先考虑 Canvas 或 WebGL。

当前不采用 CudaText 作为产品基础。

CudaText 仍作为参考资料，用于参考：

- 大文件降级策略。
- micromap/minimap 设计思想。
- 查找和导航体验。
- 只读编辑器行为。
- 大文件处理中的边界问题。

## CudaText 可行性结论

仓库中包含 `CudaText/`，用于分析和参考。

从本地 CudaText 文档和代码中得到的有用事实：

- CudaText 是跨平台文本编辑器，使用 Free Pascal + Lazarus 编写。
- 它依赖 ATSynEdit 等编辑器组件。
- 其文档声称在 10-100 MB 文件场景下比 VS Code 更稳。
- 它内置 minimap/micromap 概念，并通过 Python API 暴露 marker 和 micromap column 相关能力。
- 它会在大文件场景下主动禁用高成本能力，例如普通 lexer、自动换行、折叠和动态高亮。

不把 CudaText 作为主实现的原因：

- 本项目核心需求是 append-only 实时流和 socket 数据，而 CudaText 主要是文档/编辑器模型。
- CudaText 插件 API 基于 Python 事件模型，不适合高吞吐、异步数据接入主链路。
- 深度定制需要 Free Pascal、Lazarus、ATSynEdit 经验，维护门槛较高。
- CudaText 的 minimap/micromap 偏编辑器 marker，而本项目需要面向 log 语义事件的概览图和可点击 JSON 事件。
- CudaText 常规文档加载的内存占用可能明显高于专用虚拟化 log viewer。

当前建议：

- 只把 CudaText 作为参考。
- 如果项目负责人要求，可以做短期 CudaText POC，但不应阻塞 Tauri + Rust 主路线。

## 核心实现模型

采用 append-only 数据模型。

Rust core 负责：

- 文件 tail。
- TCP socket 连接和重连。
- 协议 frame 解码。
- 文本解码和换行规范化。
- 行切分。
- 字节偏移和行号索引。
- 特殊 marker 检测。
- JSON payload 提取和校验。
- 搜索索引和搜索执行。
- 历史记录和用户状态持久化。
- 有界内存和背压策略。

前端负责：

- 数据源选择和历史记录 UI。
- 虚拟化只读文本 viewport。
- 行号 gutter。
- 可见行轻量日志着色。
- 搜索 UI 和搜索结果跳转。
- minimap/micromap 渲染。
- 解析事件的 JSON viewer。
- minimap 坐标与 log 偏移/行号之间的交互映射。

## 存储和索引建议

每个打开的数据源或 session 维护：

- 原始 append-only segment，可根据大小和生命周期放在内存、临时文件或 mmap 文件中。
- `line_number -> byte_offset` 索引。
- `marker_id -> line_number, byte_offset, marker_type, color, json_range` 索引。
- 如果 marker 协议包含等级信息，可维护 `line_number -> severity/type` 元数据。
- 第一版功能稳定后，再考虑搜索索引。

前端不应该持有完整 log 文本。前端应向 Rust 请求可见行范围和 marker 摘要。

阶段 1/2 当前实现：

- Rust command `open_log_file(path)` 打开 UTF-8/UTF-8 lossy 文本文件，建立当前文件 session，并返回 `sessionId`、路径、文件大小和行数。
- Rust command `get_log_lines(sessionId, startLine, lineCount)` 只读取指定行范围，返回 1-based 行号和文本。
- Rust command `refresh_log_file(sessionId)` 检查当前文件大小；文件变大时只读取新增字节并增量更新行偏移索引，文件变小时按截断/轮转处理并重新建立当前文件索引。
- 当前行索引只保存 `line_number -> byte_offset`，原始文件内容仍保留在磁盘；读取可见行时通过 seek + byte range 读取；追加刷新同样不把完整文件读入内存。
- 当前文件索引在 Tauri async blocking 线程池中构建，并返回索引耗时；后续 100 MB 以上体验优化应继续补充进度状态和取消。
- 阶段 2 第一版使用前端定时调用 `refresh_log_file` 的轮询模型，而不是直接引入平台文件 watcher；该方案优先保证 Windows/macOS 行为一致，后续如轮询成本或延迟不可接受再替换为 watcher。

阶段 3 第一版当前实现：

- Rust command `get_log_markers(sessionId, startLine?, endLine?)` 返回当前 session 的 marker 摘要，可按行范围过滤。
- Rust command `get_marker_payload(sessionId, markerId)` 按需返回 marker body；前端不在 marker 摘要中持有完整 payload。为避免超大 marker 详情卡死 UI，当前返回给前端的 payload 预览限制为 1 MiB；超限时标记为截断预览，不返回 JSON tree。
- 当前已实现 `Send Message` / `Receive Message` 网络消息块提取，字段包括 `direction`、`message_id`、`message_name`、起止行号、起止字节偏移、颜色和 JSON 解析状态。
- 消息块结束规则：优先遇到 `============================================` 分隔线结束；若缺少分隔线，则遇到下一条消息 header 前结束；文件结尾仍会关闭当前块。
- 消息 body 尝试按严格 JSON 解析；解析失败时保留 raw text 并标记 `parse_status = raw`，不影响 marker 生成。
- 消息 marker 的颜色由 `message_id` 通过稳定 hash 计算得到，同一个消息 ID 在多次运行中应得到同一个颜色。
- 消息 marker 在 minimap 横向位置由 `message_id / max_message_id` 决定，`max_message_id` 使用当前 session 已识别消息中的最大 ID；同一个消息 ID 在同一个 session 中应保持同一横向位置。
- 前端 minimap 使用两张 Canvas：顶部全局 marker 条横向映射整个 log 的行号范围，并绘制当前视口对应的红色线框矩形；右侧 minimap 按当前 8 个视口高度的连续局部范围纵向映射 marker，并绘制贴边、无边线的视口矩形。消息 marker 使用三角形，`Receive` 和 `Send` 使用不同朝向；其他 marker 使用圆点。点击任一 minimap 中的 marker 后，若该 marker 当前不在视口内，则将其起始行居中；若已在视口内，则保持当前阅读位置不变，同时加载 payload。选中的 marker 必须在顶部全局 marker 条和右侧 minimap 中用高对比圆环框住；可见行中该 marker 覆盖范围内的行号 gutter 和文本行背景都需要使用独立背景色强调，且必须覆盖 marker 首行已有的默认 marker 背景色。
- 右侧 minimap 同时维护两个坐标系：
  - 滑块坐标系：矩形高度固定为 Canvas 高度的 1/8；矩形 top 在整个轨道中的比例映射为全文件 viewer 可滚动范围。拖动矩形只使用全文件范围，不受右侧当前 marker 展示范围限制。
  - Marker 坐标系：右侧 Canvas 展示一个连续的 8 视口窗口。该窗口由当前 `firstVisibleLine` 和全文件滚动比例共同计算，使当前视口范围映射到矩形框内部；marker 只在落入该窗口时绘制，并按窗口内相对行号映射到纵向位置。
- 右侧 minimap 的滑块位置、marker 窗口和 viewer 可见行都必须由同一个当前视口状态派生；拖动滑块时需要立即同步 viewer scrollTop/firstVisibleLine，使 marker 位置和矩形位置一起更新。矩形内点击不改变视口，矩形上/下方点击分别按一个当前视口高度向上/向下翻动。
- 当前已补充轻量 extractor：单行 JSON 事件（优先用 `event_name` 作为标题）、`ChangeState ... { ... }` 块、Lua `stack traceback:` 块、基础关键字 marker（error/failed/not found/exception/warn/corrupt/currupted）。
- marker 规则配置入口位于顶部工具栏尾部齿轮按钮；当前前后端共用同一份规则语义：Rust 扫描侧负责按配置生成 marker，前端只负责展示与文档导出，不能再根据硬编码颜色二次推断 keyword marker 属于错误或警告。
- keyword marker 需要携带稳定的错误/警告子类型元数据；前端按该子类型映射当前配置颜色，使颜色修改可对已打开文件即时生效，而关键字集合本身仍需重新扫描后才更新。
- 当前已实现第一版规则管理能力：`message_blocks`、`error_stack`、`json_event`、`state_change`、`keyword` 五类 extractor 支持启用/禁用；该开关属于提取规则配置，需重新扫描后生效。
- marker 配置后续应扩展为“规则系统”而不只是颜色面板；第一优先级的扩展空间：
  - 消息块规则：起始模式、结束策略、标题拼装、颜色策略可配置。
  - JSON / ChangeState 规则：标题字段、起始关键字、结束条件、解析模式可配置。
  - keyword 规则：支持 success/info/warning/error/critical 多级分类、优先级、大小写敏感、整词/包含/正则匹配、排除词。
  - stack trace 规则：起始行模式、续行模式、最大续行数、按 Lua/C#/Unity 模板分组开关。
  - 规则管理：启用/禁用、顺序调整、导入/导出、全局默认规则与按数据源覆盖。
  - 展示配置：marker 形状、列表默认过滤、文档导出格式可配置。
- 规则生效语义：
  - 只影响展示层的配置（颜色、形状、列表过滤）应即时生效，不要求重新扫描。
  - 影响提取结果的配置（关键字集合、起始/结束规则、JSON 标题字段等）必须在重新扫描后生效。
  - 前端 UI 必须明确区分这两类配置，避免用户误以为所有修改都会即时改变 marker 集合。
- `stack traceback:` 多行 marker 不能仅靠时间戳结束；需要按续行特征（Lua/C# 栈帧、`(Filename: ...)`、空行等）收口，遇到普通日志行时立即结束，避免错误吞并到文件末尾。
- 当前 marker 索引在打开文件后构建；文件追加或截断刷新后会重建 marker 索引。该方案先保证正确性，后续高频 tail 压测如暴露成本，再改为增量 marker 扫描。

## Socket 协议

Socket 模式第一版使用 `logscope-frame-v1`，这是面向测试和早期集成的 length-prefixed framed protocol，而不是无边界裸文本流。

Frame 格式：

- 4 字节 big-endian unsigned length，表示后续 JSON payload 的字节数。
- JSON payload 使用 UTF-8 编码。
- payload 必须包含 `version: 1` 和 `recordType`。
- 当前支持 `recordType = "log.batch"`，字段为 `records: [{ "text": "..." }]`；每个 record 的 `text` 表示一条或多条可追加文本，Rust 写入 append-only 临时 log 时会补齐末尾换行。
- 当前支持 `recordType = "log.text"`，字段为 `payload: "..."`，用于简单文本 frame。
- 单个 frame 当前限制为 8 MB，避免异常长度导致无限内存增长。

阶段 5 第一版实现：

- Rust command `connect_log_socket(host, port)` 主动 TCP 连接服务端，连接成功后创建一个临时 socket session 文件。
- socket reader 后台读取 `logscope-frame-v1` frame，将 record 文本追加到临时文件。
- 前端继续通过既有 `refresh_log_file`、`get_log_lines`、`get_log_markers` 路径读取 socket session，因此 socket 流复用现有虚拟化 viewer、follow tail、搜索和 marker/minimap 能力。
- 仓库提供 `scripts/logscope_socket_server.py` 作为本地测试服务端，默认监听 `0.0.0.0:8765`，持续发送随机 log，并定期伪造单行 JSON marker 和 `Send/Receive Message` marker 块；如只需本机自测，可显式传 `--host 127.0.0.1`。
- 若 `scripts/logscope_socket_server.py` 开启 UDP discovery 但传入 `--host 127.0.0.1` 或 `localhost`，脚本应自动切换为 `0.0.0.0` 并打印提示，避免 discovery 暴露一个实际只监听回环地址的 TCP 端口。
- 仓库提供 `scripts/LogSender.cs` 作为 Unity 侧发送端参考实现：`LogSender.Instance.Configure(subnetmask, name)` 启动 TCP 服务和 UDP 9876 发现广播，默认从调用方请求的 TCP 端口开始监听；若端口被同机其他 sender 占用，则最多继续尝试后续 3 个端口（共 4 次，例如请求 9876 时会尝试到 9879），并为每次尝试成功/失败输出日志，最终把实际监听端口写入 discovery 广播。`SendLog(log)` 按 `log.batch` frame 发送到已连接客户端；`name` 直接前置拼接到主机名用于发现列表展示，`subnetmask` 可传子网掩码或广播地址。
- UDP discovery 接收端如发现广播里的 `host` 为空、`127.0.0.1`、`0.0.0.0` 或 `localhost`，应回退为 UDP 包源地址，避免跨机器连接时误连到本机回环地址。
- `scripts/LogSender.cs` 的本机 IPv4 选择应优先使用基于默认路由的 UDP probe 结果；只有当 probe 失败或返回回环/未指定地址时，才退回到已启用网卡上的私有 IPv4 枚举。不要默认选“第一张私网网卡”，否则在 VPN / Docker / VM 多网卡场景下容易广播出不可达地址。
- “连接 Socket”弹窗采用上下布局：上方为 UDP discovery 连接列表，下方为 `IP`、`端口` 输入框和独立连接按钮。点击上方列表项只负责把 `host/port` 回填到底部输入框；输入框中的 `host/port` 若与上方列表某项完全匹配，则该项高亮显示。点击底部连接按钮时一律使用当前输入框的 `host/port` 发起连接；若存在匹配的 discovery 项，则同时保存其 `hostname`，否则以空 `hostname` 连接并持久化。弹窗不提供右上角关闭按钮，支持 `Esc` 或点击对话框外部关闭；`IP/端口` label 与各自输入框同一行展示。

当前限制：

- socket session 第一版没有显式取消、重连和连接状态事件；连接断开时后台 reader 停止，前端仍可查看已接收内容。
- marker 仍通过刷新时重建索引获得，后续高频流压测如暴露成本，应改为增量 marker 扫描。

## UDP 广播发现协议

服务器端支持通过 `logscope-discovery-v1` UDP 广播协议向局域网通告自身存在，LogScope 客户端在 Connect Socket 界面自动发现并列出可用服务器。

### 协议格式

- 传输方式：UDP 广播（默认 `255.255.255.255`，可通过服务器 `--broadcast-addr` 参数配置为子网定向广播地址）。
- 端口：`9876`。服务器不绑定该端口（避免与客户端冲突），仅向该端口发送广播包；客户端绑定该端口接收。
- 发送间隔：每 3 秒一次。
- Payload：UTF-8 编码 JSON，字段如下：

| 字段 | 类型 | 说明 |
|------|------|------|
| `protocol` | string | 固定 `"logscope-discovery-v1"` |
| `host` | string | 服务器 IP（用于后续 TCP 连接） |
| `port` | number | 服务器 TCP 监听端口 |
| `hostname` | string | 服务器主机名，用于 UI 展示 |

### 服务器端行为

- `scripts/logscope_socket_server.py` 启动后默认开启 UDP 广播（`--no-broadcast` 可禁用）。
- 广播地址通过 `--broadcast-addr` 配置，默认 `255.255.255.255`。
- 服务器 IP 自动检测：绑定特定地址则使用该地址，否则通过 dummy UDP connect 获取本机局域网 IP。

### 客户端行为

- Rust command `start_udp_discovery()` 在端口 9876-9879 各启动一个监听线程，解析收到的 JSON 并通过 `udp-server-discovered` 事件推送到前端。
- Rust command `stop_udp_discovery()` 设置停止标志，监听线程在超时后退出。
- 前端打开 Connect Socket 弹窗时自动调用 `start_udp_discovery()`，关闭时调用 `stop_udp_discovery()`。
- Connect Socket 弹窗不再允许手工输入 host/port，只展示发现到的 socket 连接列表；列表项按 `host:port` 去重，支持滚动显示至少 3 个连接。用户先单选一个列表项，再通过显式“连接”按钮发起 TCP 连接。
- UDP 发现节点的唯一身份是规范化后的 `host + port`；`hostname` 仅用于展示，不参与去重。同名但 IP 或端口不同的节点必须分别显示，同一 `host:port` 的重复广播则更新原条目。
- 用户点击刷新按钮时会清空当前列表并重新启动 discovery 监听；服务器仍在广播时会重新填充。

## 持久化与历史记录

阶段 6 第一版使用轻量 JSON 结构化存储，不引入 SQLite。存储文件位于 Tauri app data 目录的 `state-v1.json`，包含 `schemaVersion = 1`。

当前持久化内容：

- 最近打开文件：路径、显示名、最近打开时间，最多保留 12 条。
- 最近连接 socket：host、port、显示名、最近打开时间，最多保留 12 条。
- 最近数据源：记录上一次打开的是文件还是 socket endpoint；启动时不自动打开或连接，用户可从数据源面板主动恢复。
- 收藏（Favorites）：文件路径或 socket endpoint、自定义显示名、颜色标签，最多保留 50 条；收藏只出现在原生应用菜单，不在页面内渲染列表。
- 低风险 UI 状态：Dark 配色方案（`monokai` / `nord` / `dracula` / `forest` / `obsidian`）、follow tail、顶部全局 marker 条显示状态、右侧 minimap 显示状态、日志着色模式、最近搜索词和查找选项。

Rust command：

- `get_persisted_state()`：读取持久化状态；文件不存在或 JSON 损坏时回退安全默认值。
- `save_ui_state(uiState)`：保存低风险 UI 状态，并保持历史数据源不变。
- `open_log_file(path)` 成功后自动记录最近文件和最近数据源。
- `connect_log_socket(host, port)` 成功后自动记录最近 socket endpoint 和最近数据源。

前端启动后会加载持久化状态并恢复 UI 偏好；最近文件和最近 socket 会显示在数据源面板，可一键重新打开/连接。状态损坏不阻塞应用启动。

收藏颜色标签：

- 内置调色板固定为 8 色（`#60a5fa` 蓝、`#34d399` 绿、`#fbbf24` 黄、`#f87171` 红、`#a78bfa` 紫、`#f472b6` 粉、`#22d3ee` 青、`#94a3b8` 灰），默认 `#60a5fa`。
- 调色板在 `src-tauri/src/lib.rs` 的 `FAVORITE_COLORS` 与 `src/main.tsx` 的 `FAVORITE_COLORS` 中成对维护，修改时必须同步。
- 存储的 `color` 在读取时由 `normalize_favorite_color` 归一化：不在调色板内或为空的旧数据回退为默认色，因此 `state-v1.json` 兼容旧版本。
- 颜色标签通过原生菜单图标呈现：`favorite_color_icon` 生成 36x36 RGBA 抗锯齿实心圆，macOS 由 muda 缩放到 18pt 高，Windows 下采样到 16x16，因此收藏项使用 `IconMenuItem` 而非普通 `MenuItem`。
- Favorites 菜单结构为：收藏项列表 → 分隔线 → `Add to Favorites` → `Edit Favorites` 子菜单 → `Remove from Favorites` 子菜单。收藏项之间也插入原生分隔线，因为原生菜单不支持逐项 padding，这是增加行间距的唯一可靠方式。
- `Edit Favorites` 子菜单列出全部收藏；点击后用同一个收藏对话框预填当前名称和颜色，确认时调用 Rust command `update_favorite(kind, path/host/port, customName, color)` 更新持久化项，名称清空时回退为路径或 `host:port`。修改后立即重建原生菜单。
- Windows 进程启动时调用 `SetCurrentProcessExplicitAppUserModelID("com.logscope.viewer")`（`src-tauri/src/lib.rs`），使 MSI/NSIS 安装副本、不同安装目录的查询副本以及同时运行的多个实例在任务栏归入同一个应用图标；它不会删除历史安装目录或快捷方式，旧副本仍需用户自行清理。

当前限制：

- 暂未提供删除单条历史记录、清空历史记录和迁移 UI。
- 多标签运行期标签不写入持久化配置；最近来源仅供用户主动打开，不在启动时自动读取文件或连接 Socket。

## 性能基准与降级策略

阶段 7 第一版保留轻量观测入口，但不再内置 fixture 生成与 benchmark command：

- 应用菜单只保留 File 和 Favorites；原先的 Debug 菜单（fixture 生成、core benchmark、command 自检）已移除，`generate_log_fixture`、`run_core_benchmark`、`health_check`、`open_file_placeholder` 等 command 及对应前端入口一并删除。
- 性能验证改为人工准备 log 样本后直接打开；需要基准数据时在开发环境临时添加测试代码，不再作为产品内菜单暴露。
- 状态栏展示当前虚拟化 DOM 行数/缓存行数，以及顶部全局 marker 条和右侧 minimap 最近一次 Canvas 绘制总耗时。
- 打开 100 MB 及以上文件时，前端自动降级为仅 severity 着色；打开 300 MB 及以上文件时，还会默认隐藏右侧 minimap。用户仍可通过状态栏手动恢复显示模式。

当前限制：

- 暂无应用内 smoke benchmark，性能回归需依赖独立 Criterion/系统级峰值内存基准。
- 暂未记录跨平台 app data、真实 100 MB/300 MB 样本和 socket burst 的长期数据表。
- Rust 索引仍是一次性构建；阶段 7 只实现了显示侧降级，渐进式索引和搜索取消仍留待后续切片。

## 打包与发布

阶段 8 第一版采用 Tauri 原生打包能力，产品名为 `LogScope`，bundle identifier 为 `com.logscope.viewer`。

当前打包与发布入口（已接入 `desktop-publish-updater` 自建服务器闭环）：

- 配置中心：`scripts/updater.config.json`（`appSlug: "log-scope"`，`downloadBaseUrl: "https://leafserver.work:9443/downloads/log-scope"`，`remoteUploadDir: "/home/leaf/public_download/log-scope"`，`macos.universal: true`）。因为 `package.json` 启用了 `"type": "module"`，配套脚本 `scripts/configure-updater.js`、`scripts/tauri-build.js`、`scripts/publish-desktop.js`、`scripts/set-version.js` 均为 ESM 实现（仅远端 `node -e` 清理脚本保持 CommonJS）。
- 一键发布：`yarn run publish:desktop`（依次执行 `tauri:build`、`publish:manifest`、`publish:upload`）；也可分步运行 `yarn run tauri:build`、`yarn run publish:manifest`、`yarn run publish:upload`。macOS 下 `scripts/tauri-build.js` 默认设置 `CI=true` 跳过 Finder AppleScript，避免本地与 SSH 会话中 DMG 打包触发 `hdiutil: Resource busy`（如需覆盖可显式传 `CI=false`）。
- 固定命名产物与原子上传：macOS 产出 `log-scope_darwin_universal.dmg`、`log-scope_darwin_universal.app.tar.gz`、`.sig` 与 `latest.json`（`platforms` 同时写入 `darwin-aarch64` 与 `darwin-x86_64`）；Windows 产出 `log-scope_windows_x86_64.msi`（或 `.exe`）、`.sig` 与 `latest.json`。上传脚本按 macOS `en0`/`en1` IPv4 是否匹配 `192.168.50.*` 自动选择 SSH 别名 `toolkit` 或 `toolkit_remote`（可通过 `DESKTOP_UPDATER_SSH_ALIAS` 覆盖），先以临时前缀上传至远端子目录，再逐个 `mv -f` 覆盖产物，最后一步 `mv -f` 切换 `latest.json`。
- 版本号同步：`yarn run version:set <semver>` 同步修改 `package.json`、`src-tauri/tauri.conf.json`、`src-tauri/Cargo.toml`、`src-tauri/Cargo.lock`（以及可选 WiX 模板）；`yarn run patch` 保持可用。
- 原生辅助脚本 `scripts/package-macos.sh`（`yarn run package:macos`）与 `scripts/package-windows.ps1`（`yarn run package:windows`）仍保留。

图标资源由 `src-tauri/icons/icon.png` 生成，并已补齐 Tauri 打包需要的 `.icns`、`.ico` 和 PNG 尺寸资源。后续更换图标时统一执行 `yarn run icons:sync` 更新全部派生图标；该脚本内部等价于 `tauri icon src-tauri/icons/icon.png --output src-tauri/icons`。图标更新后需重新跑至少 macOS 打包 smoke test。

GitHub Actions 自动构建：

- `.github/workflows/ci.yml` 在 `main`/`master` push 和 pull request 上，对 macOS 与 Windows 双平台执行 `yarn checktsc`、`yarn build` 和 `cargo check --locked`。
- `.github/workflows/release.yml` 在推送 `v*` 标签时，使用 `tauri-apps/tauri-action` 构建 macOS universal（`aarch64` + `x86_64`）`.dmg` 与 Windows `nsis`/`msi` 安装包，并上传到对应 GitHub Release；手动触发工作流时只构建并上传 artifact，不创建 Release。
- CI 产物默认未签名；Apple 签名/公证需在仓库 Secrets 配置证书后取消 `release.yml` 中签名相关注释。
- `README.md` 面向 GitHub 访客介绍背景、功能和发布流程；架构与决策细节仍以本文档为准。

### 应用内自动更新

- 采用 Tauri 官方 `tauri-plugin-updater` 与 `tauri-plugin-process`（仅在 `cfg(any(target_os = "macos", windows))` 依赖与初始化），更新端点由 `scripts/configure-updater.js` 自动同步为 `https://leafserver.work:9443/downloads/log-scope/{{target}}/latest.json`。
- 支持**同版本号覆盖更新**：
  1. `scripts/tauri-build.js` 在编译前生成唯一时间戳，注入 `DESKTOP_BUILD_TIME_UNIX` 与 `DESKTOP_PUB_DATE`（及 `DESKTOP_UPDATER_PUB_DATE`），并写入 `src-tauri/target/updater-build-info.json`。
  2. `src-tauri/build.rs` 通过 `cargo:rerun-if-env-changed` 与 `cargo:rustc-env` 将构建时间戳固化进二进制，确保同版本重编时也会重新注入。
  3. `scripts/publish-desktop.js manifest` 读取同一份 `updater-build-info.json` 写入 `latest.json` 的 `pub_date`（切勿跳过 `tauri:build` 单独跑 `publish:manifest`，否则会导致循环提示更新）。
  4. 客户端先以 `Cache-Control: no-cache` 调用 `@tauri-apps/plugin-updater` 的 `check()` 检测更高 SemVer；若无更高版本，再调用 `get_desktop_build_info` 与 `get_desktop_latest_manifest_info` 比较时间戳，仅当归一化版本号一致且 `remoteMs > localMs`（严格大于）时判定为同版本新构建。
- 前端更新逻辑集中在 `src/services/desktopUpdater.ts` 与 `src/DesktopUpdateStartupCheck.tsx`：
  - 正式构建启动时自动静默检查（开发态 `import.meta.env.DEV` 跳过）；发现新版本或同版本新构建后弹窗提示，同步调用 `set_available_desktop_update` 更新菜单栏 `Help 🔴` 红点；确认后下载、验签、覆盖安装并调用 `relaunch()` 重启。
  - 原生菜单 `Help → Check for Updates...` 通过 `menu-event` 触发同一弹窗进行手动检查；已为最新时展示本地与远端构建时间，并保留「强制覆盖重装」入口（调用 `force_desktop_reinstall`）。
- Rust 侧位于 `src-tauri/src/update.rs`，暴露 `get_desktop_build_info`、`get_desktop_latest_manifest_info`、`force_desktop_reinstall`、`set_available_desktop_update` 四个命令（保持 `DesktopBuildInfo` / `DesktopLatestManifestInfo` 字段为默认 `snake_case`，与前端服务一致）。`get_desktop_latest_manifest_info` 与 `force_desktop_reinstall` 复用 `app.updater_builder().header("Cache-Control", "no-cache")?.version_comparator(|_, _| true)`，零硬编码 URL、无需额外引入 `reqwest`。重装期间通过 `desktop-update-progress` 事件节流回报进度，并由 RAII 锁防止并发安装。
- 独立签名密钥对：已为本仓库生成专用 minisign 密钥，私钥位于 `src-tauri/updater-private.key`（已加入 `.gitignore`，严禁提交或与其他项目混用；如有密码可放 `src-tauri/updater-private.key.password` 或通过 `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` 注入），公钥写入 `src-tauri/tauri.conf.json` 的 `plugins.updater.pubkey`，并保持 `requireSignedVersion: true`。
- 服务端防缓存要求：Nginx `/downloads/` 映射至 `/home/leaf/public_download/`，并对 `latest.json` 与固定命名产物返回 `Cache-Control: no-cache`（或 `no-store`），避免同版本覆盖后客户端读取旧清单或旧包导致验签失败。
- 常用环境变量覆盖：`DESKTOP_UPDATER_BASE_URL`、`DESKTOP_UPDATER_REMOTE_DIR`、`DESKTOP_UPDATER_NOTES`、`DESKTOP_UPDATER_PUB_DATE`、`DESKTOP_UPDATER_SSH_ALIAS`、`DESKTOP_UPDATER_SKIP_CLEANUP=1`、`TAURI_SIGNING_PRIVATE_KEY`、`TAURI_SIGNING_PRIVATE_KEY_PASSWORD`。
- 更新失败时弹窗展示原因并提示从 `https://leafserver.work:9443/downloads/log-scope/` 手动下载安装包。

未签名产物的分发约束（README「安装与首次运行」一节的依据）：

- macOS 未签名 + 未公证的 app 会被 Gatekeeper 拦截，首次打开需右键「打开」、执行 `xattr -dr com.apple.quarantine <app>` 或走系统设置「仍要打开」，三条路径需在 README 中同时给出。
- Windows 未签名安装包会触发 SmartScreen「更多信息 → 仍要运行」，并可能被 Defender 隔离；说明需包含还原路径。
- Windows 的 NSIS 与 MSI 安装包只能二选一安装；两者安装目录与卸载项不同，同时安装会留下两套快捷方式。应用通过固定 AppUserModelID 把运行实例归入同一任务栏图标，但不会自动删除历史目录或快捷方式。
- 每个 GitHub Release 自动附带的 `Source code (zip)` / `Source code (tar.gz)` 不是可执行程序，README 必须显式澄清，否则用户会误以为下载即可运行。
- 运行时不要求用户安装 Node.js 或 Rust；Windows 依赖系统 WebView2。
- 持久化文件为 Tauri app data 目录下的 `state-v1.json`，macOS 位于 `~/Library/Application Support/com.logscope.viewer/`，Windows 位于 `%APPDATA%\com.logscope.viewer\`；卸载说明应包含该目录以支持彻底清理。
- 局域网自动发现监听 UDP `9876`，首次运行可能触发系统防火墙授权弹窗。

## 虚拟化 Viewer 要求

不要把 50-100 MB log 加载进普通 DOM 节点或通用编辑器文档。

viewer 应该：

- 只渲染可见行和少量 overscan。
- 初期使用固定行高，便于性能优化和位置映射。
- 阶段 1 前端固定行高为 24px，滚动时按可见区高度和 overscan 计算 `get_log_lines` 请求范围。
- 阶段 1 前端维护有界行缓存，快速滚动时先渲染目标行号和占位行，待 Rust 返回后逐行填充；不缓存完整文件内容。
- 应用根布局固定在 100vh 内，左侧操作栏和右侧 viewer 分别滚动，避免滚动 log 时带动操作栏；右侧 viewer 外层只负责纵向滚动，滚动条位于 minimap 右侧；log 文本列内部独立负责横向滚动，minimap 不参与横向滚动上下文。
- 顶部全局 marker 条和右侧 minimap 可从底部状态栏隐藏/显示；隐藏时对应布局区域应收缩，不保留空白占位。
- viewer 纵向滚动条和 log 文本横向滚动条的轨道背景必须与 log 文本背景色一致，避免在深色文本区右侧或底部露出平台默认浅色滚动槽。
- 快速滚动时，viewer 外层滚动空间、sticky viewport、可见行容器、行号 gutter 和占位行都必须铺固定深色背景，避免数据尚未刷新时露出默认白底；占位行不显示横向 skeleton 条，以免加载延迟被放大成闪屏。
- viewer 滚动空间必须至少覆盖当前 viewport，并在文本总高度后保留一行底部余量，避免短文件或滚动到底时最后一行被 sticky/overflow 边界裁剪。
- 大文件默认关闭自动换行，参考 CudaText 的降级思想。
- 文本显示需要轻量着色，参考 CudaText `Log files ^` lite lexer 的思路：只对可见行和少量 overscan 做逐行规则匹配，不保存全量 token，不运行完整语法 lexer。
- 第一版日志着色优先识别整行 severity 背景/前景和少量行内 token：success、error/exception/fail/fatal/crash、warning/critical/conflict/invalid/not found/out of date、括号/方括号/花括号片段、数字/时间戳、简单 identifier。
- 着色规则必须有明确成本上限：大小写不敏感；每行只处理有限长度，建议默认最多前 4 KB；超长行超过阈值部分按普通文本显示；规则数量保持小且固定。
- 日志着色不得影响索引、tail、搜索和滚动主链路；如果渲染耗时在大文件或高频 tail 场景下变高，必须支持关闭或降级为仅 severity 行级着色。着色模式入口放在底部状态栏尾部的图标按钮组，不放在左侧操作栏。
- 支持行号 gutter，并避免布局抖动。
- 搜索高亮和语义行标记只作用在可见范围或摘要数据上。
- 搜索匹配高亮与 marker 行背景应覆盖或叠加在日志着色之上，避免被基础 token 颜色吞掉。
- 追加新数据时，不应打断用户当前阅读位置；只有用户处于 follow tail 模式时才自动跟随末尾。
- 阶段 2 前端已加入 follow tail 开关。开启时追加行会滚动到末尾；关闭时只更新总行数并显示新增行提示，不强制改变当前阅读位置。
- 浏览器 DOM 对 `scrollHeight` 有上限约束（Chromium 约 16,777,216 px，即 2²⁴ px）。当文件行数导致自然高度（`lineCount × ROW_HEIGHT`）超过此限制时，前端启用虚拟滚动坐标映射：DOM 滚动空间高度上限为 `MAX_SCROLL_HEIGHT`（10,000,000 px），通过比率换算在 DOM `scrollTop` 和逻辑行号之间双向转换。所有 `scrollTop → line` 和 `line → scrollTop` 的转换统一通过 `scrollTopToLine()` 和 `lineToScrollTop()` 辅助函数完成；可见行容器的 CSS `translateY` 偏移通过 `lineToVisibleOffset()` 计算。对于小文件（自然高度未超限），这些函数退化为原始的 `scrollTop / ROW_HEIGHT` 直接换算，无额外开销。

可选前端实现：

- 自研 React/Solid/Svelte 虚拟列表 + Canvas minimap。
- 如果 DOM 行渲染性能不足，可改为 Canvas 文本渲染。
- 不建议把 Monaco/CodeMirror 作为大文件主文档承载方案，除非经过强约束和基准测试。

## 大文件降级策略

参考 CudaText 的思想，而不是复制其实现。

大文件或高行数场景下：

- 关闭自动换行。
- 避免全量语法高亮。
- 日志文本着色只允许采用 lite lexer 风格的可见行规则匹配；不得引入需要全文件 token 状态或完整 AST 的语法系统。
- 避免全量 JSON 解析。
- 避免全量 DOM 渲染。
- 避免对每一行做昂贵 decoration，除非该行可见或被摘要索引需要。
- 使用后台任务进行扫描和索引。
- 索引尚未完成时，minimap 可以先展示近似/渐进式数据。

加载和流式接收数据时，应用必须保持响应。

## 查找体验

查找体验应接近编辑器：

- 支持 find next / find previous。
- 高亮可见范围内的匹配项。
- 当查找浮层已经打开时，再次按 `Ctrl+F` 必须优先把焦点放回查找输入框；若当前 viewer 内有选中文本，则先用选中文本覆盖查找输入框；若输入框已聚焦且无新选区，则保留/选中当前输入内容，避免快捷键落空。
- `F3` / `Shift+F3` 属于窗体级全局查找遍历快捷键；即使当前焦点在查找输入框等可编辑控件内，也必须继续生效，不应被局部输入事件吞掉。
- `F3` / `Shift+F3` 既然是全局查找遍历快捷键，也必须严格受“循环查找”开关约束；当当前方向上从视口起点到文件边界都没有更多命中且关闭循环查找时，不得自动绕回到另一端。
- Ctrl+F 首次查找、find next 和 find previous 命中后，只有当目标匹配项不在当前视口内时才滚动并居中；如果匹配项已经在视口内，不应改变当前视口位置。
- 查找遍历时，如果当前激活命中已经离开视口，则后续 `F3` / `Shift+F3` 需要改为从当前视口起始行重新找下一个/上一个，而不是继续沿用旧命中位置。
- 查找遍历命中后，如果纵向已在视口内但横向被裁切，则只在该次命中激活时补做一次横向滚动显露，让匹配片段落入可视区域；不要在常规滚动过程中持续测量或同步滚动。
- 用户在 viewer 内选中一个完整词时，当前视口内所有与该词完全匹配的其它词都需要显示边框；被选中的词本身只保留原生选择效果，不额外显示边框。该效果只针对可见行计算，不为全文件创建 decoration。
- 搜索高亮需要与日志着色共存；匹配项视觉优先级高于基础日志 token 颜色。
- 如果全量计数成本高，可以渐进统计匹配数量。
- 支持跳转到行号或偏移。
- 第一版优先支持普通文本查找。
- Regex 在基础查找路径稳定且足够快之后再加入。

大文件和实时数据场景下：

- 搜索可以是渐进式。
- 如果全量扫描尚未完成，应明确表现为“部分结果”。
- 新数据追加后，尽量保持当前搜索结果位置稳定。

阶段 4 第一版当前实现：

- Rust command `search_log_text(sessionId, query, startLine?, startColumn?, direction, caseSensitive, useRegex?, wholeWord?, wrapAround?, findAll?)` 支持 `next` / `previous`、Regex、大小写开关、全字匹配、绕回扫描和“查找所有”模式。
- 搜索 command 只在锁内复制当前 session 的只读快照（路径、文件大小、行偏移），实际文件扫描在 blocking 线程中基于快照执行，避免长时间占用 session 锁阻塞可见行读取和 tail refresh。
- 查找栏包含 Regex、大小写、全字匹配、循环查找、查找所有 5 个开关；查找所有默认开启。
- 查找所有开启时，后端顺序扫描完整文件快照并返回全部匹配、全文件匹配总数、当前命中序号、当前匹配行号、列范围、行预览、扫描行数、耗时、是否截断、是否绕回；前端显示类似 `4/54` 的当前位置、缓存当前匹配集，并把匹配行居中到 viewer。
- 查找所有关闭时，后端只按当前方向返回下一个或上一个匹配，前端不缓存全量匹配集。
- 前端查找缓存必须绑定 session、文件大小、行数、query 和查找开关；文件追加、截断、重新打开文件或查找条件变化后缓存失效，下次查找重新扫描。
- 前端搜索高亮只在当前虚拟化渲染窗口内切分 span，不为全文件创建 DOM decoration；高亮规则与 Regex、大小写和全字匹配开关保持一致。
- 前端查找跳转使用视口可见性判断：命中行已在 viewer 可见范围内时保留 scrollTop，命中行不可见时再居中滚动到该行。
- 当前前端查找遍历已加入“离开视口后从视口起点重启”的游标策略，并在当前命中横向不可见时，仅对该命中对应的高亮片段做一次按需 `scrollLeft` 调整，不把额外测量挂到普通滚动热路径。
- 前端监听 viewer 内文本选区；当选区是单个非空、无空白的词时，只在当前渲染窗口中对完全匹配该词的其它可见片段绘制边框，选区本身不叠加该边框。Ctrl+F 仍以当前选区文本作为查找词。
- 当前搜索仍是单次 command，不是真正流式增量返回；后续如 100 MB 以上体验不够，应继续补搜索任务 ID、取消 command、分批事件/轮询结果和可复用计数缓存。
- 前端已实现日志着色模式：完整着色、仅 severity 行级着色、关闭，入口位于底部状态栏。完整着色只对可见行做最多前 4 KB 的逐行 tokenization，识别括号片段、数字/时间戳和简单 identifier；超出上限的尾部按普通文本显示。

## JSON Marker 处理

某些 log 行包含特殊标记，可以从中解析 JSON 数据。

阶段 3 需要优先支持“多行消息事件”提取，典型格式如下：

- header 行包含时间、方向、消息 ID 和消息名，例如 `13:05:42	========= Receive Message ([342] S_GET_CSVFILE_RESULT) ... =========`。
- 消息体从 header 后一行开始，到下一条 header 前结束。
- header 中至少提取 `direction`、`message_id`、`message_name`、起始行号和字节偏移；消息体优先按 JSON 解析，解析失败时仍保留原始文本并生成诊断状态。

marker 规则应设计成可配置的“分层事件提取器”，而不是只内置单一语法：

- `start_pattern`：用户可配置的 header 正则，使用命名捕获组提取字段。
- `body_strategy`：第一版支持 `until_next_start`，即消息体延续到下一条 header 前。
- `body_parser`：第一版支持 `json` 和 `text`；JSON 可以是 pretty-printed 多行对象。
- `field_mapping`：把正则捕获组映射到标准字段，例如 `message_id`、`message_name`、`direction`、`timestamp`。
- `marker_type/color`：可根据方向、消息名、ID 范围或用户规则映射。

内置默认规则建议覆盖 `Send Message` / `Receive Message` 格式：

```text
^(?<line_time>\d{2}:\d{2}:\d{2}(?:[.,]\d+)?)\s+=+\s*(?<direction>Receive|Send)\s+Message\s*\(\[(?<message_id>\d+)\]\s*(?<message_name>[^)\]]+?)\)\s*(?<meta>\[[^\]]*\])?\s*=+\s*$
```

真实游戏日志中消息块会和普通日志混排。已确认的形态包括：

- 时间戳普通单行日志，例如初始化、网络状态、UI 打开、错误提示。
- 单行 JSON 事件，例如包含 `event_name` 的埋点日志。
- 以时间戳行开头、后续不带时间戳的多行块，例如 `ChangeState ... { ... }`、`_CheckProducts [`、`DataPatch: ...`。
- Lua `stack traceback:` 多行错误堆栈。
- 很长的 HTML/文本响应，可能跨多行且不适合作为 JSON 解析。
- Unity 富文本包裹的 JSON，例如 `<color=red>{ ... }</color>`。
- `Send Message` / `Receive Message` 消息块通常以一行 `============================================` 分隔，但解析不应只依赖该分隔线；下一条 header 仍应作为可靠结束边界。

因此阶段 3 的解析必须保持“原始行索引是主数据，结构化事件是旁路索引”的模型：任何规则无法识别或解析失败的内容都继续作为普通 log 行展示，不丢弃、不阻塞 viewer。第一版只对高价值结构生成 marker：网络消息、可解析 JSON 行/块、错误堆栈和可配置关键字；普通日志只用于文本展示和搜索。

尚未确定的设计点：

- 规则配置文件格式和 UI 编辑方式。
- marker type 到颜色/形状的完整映射规则。
- JSON 解析失败时诊断 marker 的展示细节。

第一版应做到：

- 检测本项目定义的 marker prefix。
- 增量解析 JSON payload。
- 将解析出的事件元数据与原始文本分开存储。
- 按行号或偏移在 minimap 上渲染圆点。
- 选中圆点后打开 JSON viewer。

## 持久化

建议使用 SQLite 或轻量结构化本地存储保存：

- 最近文件路径。
- 最近 socket endpoint。
- 数据源显示名。
- 最近打开的数据源。
- 窗口布局和状态。
- 如有必要，保存搜索历史。

核心 log 数据保留策略不应与 UI 框架强绑定。

## 性能目标

初始目标：

- 打开并索引 100 MB 文本文档时不冻结 UI。
- 在 50-100 MB log 上保持顺滑滚动。
- 内存占用有界，并明显低于朴素 full DOM / 通用编辑器加载方式。
- 能持续 tail 追加内容。
- minimap 摘要渲染与左侧可见文本渲染相互独立。

后续基准测试应覆盖：

- 50 MB、100 MB、300 MB 静态文件。
- 大量短行。
- 超长行。
- 高密度 marker 行。
- 持续 append 流。
- socket burst 输入。

## 开发注意事项

开始实现后：

- 首个开发切片建议优先完成 Tauri + TypeScript 前端 + Rust command 的最小闭环，再进入 tail、marker、搜索和 socket。
- 阶段 0 已采用 Tauri 2 + Vite + React + TypeScript 骨架；前端通过 `@tauri-apps/api/core` 调用 Rust command。
- 前端包管理器使用 Yarn 1.x；Tauri dev/build 前置命令使用 `yarn dev` 和 `yarn build`。
- VS Code 调试入口为 `.vscode/launch.json` 中的 `Tauri Dev: log_scope`，在工作区根目录执行 `yarn tauri:dev`。macOS 配置补充 Homebrew 和 Cargo 的 `PATH`，以支持从图形界面打开编辑器后直接启动。
- 文件查看主链路以 `open_log_file`、`get_log_lines` 为准；不要让调试用占位 command 回到产品菜单。
- 尽早加入可重复的性能测试路径。
- Rust core 与前端之间的 API 要清晰、显式、可版本化。
- 解析事件 metadata 应独立于视觉组件。
- 从一开始就设计取消任务和背压机制。

## 文档持续更新规则

以下情况必须更新本文档：

- 架构决策变化。
- 出现新的重要需求。
- Socket 协议被定义或修改。
- 文件、索引、搜索、minimap 的实现细节被确定。
- 基准测试暴露重要约束。
- 对 CudaText 的参考结论变得更具体。
- 后续 AI 需要的信息目前只存在于聊天记录中。

更新时保持简洁。优先写入长期有效的决策和约束，而不是逐字转录对话。
