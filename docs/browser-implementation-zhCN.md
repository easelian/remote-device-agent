# 浏览器实现与维护

[用户指南](browser-zhCN.md)说明设备配置和人工接管。[浏览器工具](browser-ai-interface-zhCN.md)列出 MCP 参数、步骤和结果。

## 运行路径与操作名称

Agent 接受四个面向 MCP 的浏览器操作和网站使用的 `browser_human`。后者处理人工接管与文件授权。

| 后端 | 条件 | 页面能力 |
| --- | --- | --- |
| Chromium CDP | Linux x86_64，构建启用 `experimental-browser-bidi`，本地策略启用 `browser.enabled`，且没有把 `browser.capability_v2` 设为 `false`（默认开启），设备上装有 Chromium | `semantic_dom_v1` 共同页面模型及会话声明的扩展 |
| Firefox BiDi | 同一构建和策略，配置 `browser.firefox_executable` 的绝对路径，具备所需 Linux namespace 和 pidfd 能力 | 同一页面模型，后端差异由能力声明和覆盖范围表示 |

`open` 默认使用 Chromium，创建会话时可用 `"browser": "firefox"` 选择 Firefox。`device_info.capabilities.browser` 的 `available` 和 `reason` 表示设备能否提供会话，`v2.backends[]` 分别给出后端状态。

[front.rs](../src/browser/runtime/v2/front.rs) 解析页面操作，调用 [v2.rs](../src/browser/runtime/v2.rs) 中的会话实现。`browser_observe`、`browser_act` 等名称仅用于内部调用。`browser_files` 由[运行时](../src/browser/runtime.rs)单独处理。

Linux 上的 Firefox 会话归 Agent 进程所有。守护进程用 pidfd 等待 Agent 或浏览器命名空间的 PID 1 退出。发起 RPC 的工作线程在空闲时回收，用户仍可继续操作原页面。Agent 退出时，守护进程终止并回收该命名空间。守护进程意外退出时，内核通知命名空间的 PID 1 退出。[进程归属与回收](../src/browser/process/firefox.rs)

## 从公开工具定位到源码

| 位置 | 维护职责 |
| --- | --- |
| Server `contracts/mcp/v1/tools-list.json`、`apps/core/src/mcp.rs`、`mcp_tools.rs`、`runtime.rs` | Gate/Core 使用公开工具目录。Core 绑定已认证主体、设备连接与 Agent 实例，处理准入、计量、操作回执及返回前的授权检查 |
| Server `apps/core/src/browser/front.rs` | 格式化页面文本、JPEG 图片和已保存的回执，按需附上接管链接 |
| [Agent RPC](../src/rpc.rs)、[操作入口](../src/browser/runtime.rs)、[页面操作](../src/browser/runtime/v2/front.rs)、[会话操作](../src/browser/runtime/v2.rs)、[控制权](../src/browser/control.rs) | Agent 持有会话、活动 tab、控制代次和原生资源，分别在提交输入和交付结果时检查控制权 |
| [共同算法](../src/browser/semantic/page.rs)、[隔离环境中的固定页面程序](../src/browser/semantic/program.js) | 采集 DOM、计算名称与记录、签发引用、复核操作目标。两种后端的记录和输入语义在此统一 |
| [CDP](../src/browser/engine/cdp)、[BiDi](../src/browser/engine/bidi)、[进程监督](../src/browser/process) | 处理协议事件、文档和脚本执行环境（realm）的身份、原生输入、待决命令、资源释放与所属进程退出 |
| [人工控制](../src/browser/runtime/human.rs)、[文件批准](../src/browser/runtime/file_approval.rs)、[私有文件](../src/browser/files)、[资料](../src/browser/profiles.rs) | Business 的 `Browser.vue`、`BrowserFileApproval.vue` 和文件页面通过经认证的人工接口访问这些资源 |

## 目标解析与结果检查

[页面入口](../src/browser/runtime/v2/front.rs)按步骤解析目标。名称或引用无法唯一定位时，先读取候选。截图坐标仅用于画布和封闭组件，使用前要核对画面和所在 frame。页面变化后重新截图。

[页面语义](../src/browser/semantic/page.rs)负责节点和记录匹配。[事件采集](../src/browser/runtime/v2/capture.rs)提供诊断线索。脚本错误、请求状态和业务结果分别核对。HTTP 200 也可能包含业务拒绝，应以目标记录或网站回执为准。

## 输入不明、人工接管与文件

需要在响应丢失后找回同一次写入时，客户端可在动作前用 `prepare_operation` 为目标工具预留并保存操作 ID。若省略，支持回执的实例由 Core 自动准备。

`Submission::enqueue` 在同一把控制锁内校验代次、将命令同步入队并标记可能的副作用。`not_sent` 表示该操作尚未提交副作用，可以在修正原因并重新观察后决定下一步。`unknown` 表示可能已经生效。

输入结果为 `unknown` 时，[`take_back`](../src/browser/runtime/v2/front.rs) 检查人工控制、关闭状态、待处理命令和对话框，再决定能否恢复会话。恢复控制权不能证明输入是否生效。

站点策略在文档请求发出前做判定。若页面移除 iframe 或离开文档使请求取消，CDP 会话可继续处理其他请求。输入结果不明时先用 `get_operation_status` 查询原回执，再检查会话和标签页状态。输入或清理仍在进行时等待结算。详见[控制权检查](../src/browser/control.rs)。

需要用户登录或验证时，用 `pause` 暂停并提供 Core 附加的接管链接。交接时禁止旧控制代次提交新输入。用户交还后重新读取页面。

`browser.persistent_profiles`、`browser.uploads`、`browser.downloads` 分别启用，默认均关闭。独立文件批准还需设备的 `capabilities.browser.extensions.file_authorization` 版本 1 可用。用户从 `files_url` 或会话列表进入“批准文件使用”，确认 tab、目标 origin 和本地文件。批准后，AI 从 `browser_files` 取得 `file_grant_id`，作为 `upload` 步骤的 `grant` 传入。Agent 将其转换为内部 `attach_file` 操作，在派发前记录授权已使用。文件字节只走授权的人工接口。[文件批准](../src/browser/runtime/file_approval.rs) · [上传存储与消费](../src/browser/files/upload.rs)

下载接收原始 HTTP 200 附件响应，要求唯一 `Content-Length` 且无压缩编码。Firefox 在私有 namespace 内处理原下载，取消进行中的下载影响整个会话。Chromium 的取消范围为单文件。`cancellation_scope` 告知用户影响范围，收到取消请求后继续核对终态。命名资料绑定主体与后端，Chromium 和 Firefox 各自独占；`open` 步骤还不能指定资料，所以目前没有会话使用命名资料。[文件与下载](../src/browser/files) · [资料命名空间](../src/browser/profiles.rs)

## 资源边界与回退

| 资源 | 当前上限 | 源码 |
| --- | --- | --- |
| 会话、tab、frame | 每设备 2 个会话。每会话 8 个 tab、32 个 frame | [runtime](../src/browser/runtime.rs)、[v2](../src/browser/runtime/v2.rs)、[types](../src/browser/semantic/types.rs) |
| CDP 拓扑 | 页面最多 32 个 frame | [CDP page](../src/browser/engine/cdp/page.rs) |
| 观察 | 默认 200 节点/20,000 字符，最大 1,000/64,000。紧凑格式默认 1,000 节点。每段遍历 5,000 节点，待遍历队列 50,000 项 | [page](../src/browser/semantic/page.rs)、[program](../src/browser/semantic/program.js) |
| 扫描与引用 | 每 frame 一个扫描、每扫描最多 1,000 强节点。空闲期 300 秒 | [page](../src/browser/semantic/page.rs)、[program](../src/browser/semantic/program.js) |
| 命名与记录 | 名称 512 Unicode 标量、32 关联、16 层、256 命名节点。记录 256 节点/4,096 标量 | [program](../src/browser/semantic/program.js)、[types](../src/browser/semantic/types.rs) |
| 可操作性诊断 | 一个有效 ref、最多 8 项原因、Agent 正文最多 4 KiB、总期限最多 1 秒。稳定性采样间隔 50 ms | [actionability](../src/browser/semantic/actionability.rs)、[page](../src/browser/semantic/page.rs)、[v2](../src/browser/runtime/v2.rs) |
| 独立文件批准 | 创建后 600 秒、不续期、一次选择。64 KiB 数据块。接口期限 20 秒，状态正文 4 KiB。与原文件共用配额 | [file approval](../src/browser/runtime/file_approval.rs)、[upload](../src/browser/files/upload.rs) |
| 增量观察基线 | 每份编码投影 256 KiB。每会话 2 份，Agent 合计 1 MiB。节点索引 4,000 项、frame 索引 128 项。创建后 60 秒、不续期 | [presentation](../src/browser/runtime/v2/presentation.rs) |
| 诊断节点身份 | 每会话 128 项/32 KiB、两会话 64 KiB。创建后 60 秒不续期。每 realm 独立 128 个 WeakRef | [evidence registry](../src/browser/runtime/v2/evidence.rs)、[DOM program](../src/browser/semantic/evidence.js) |
| 人工控制 | 公开视图租约 120 秒。内部共同语义输入许可 300 秒，并受外层视图、epoch 约束 | [v2 human](../src/browser/runtime/v2/human.rs)、[page](../src/browser/semantic/page.rs) |
| 原生完整消息 | 入站 2 MiB。出站完整 JSON 256 KiB。BiDi 单帧与完整消息分别受限 | [CDP wire](../src/browser/engine/cdp/wire.rs)、[BiDi wire](../src/browser/engine/bidi/wire.rs) |
| 待决命令与发送队列 | CDP 普通 32 槽，另有 4 个供对象、流、诊断域和诊断会话清理的槽，发送队列 36。BiDi 普通 32 | [CDP wire](../src/browser/engine/cdp/wire.rs)、[BiDi wire](../src/browser/engine/bidi/wire.rs) |
| CDP 原生 session | 每连接 128 个 attachment。单 ID 256 字节。ID 与父 ID 合计 32 KiB。退出后未结算工作最多保留 3 秒局部宽限，再关闭连接准入并恢复 | [CDP sessions](../src/browser/engine/cdp/wire/sessions.rs) |
| 协议租约 | CDP 对象 256、流 16，分类不可借用。包括 pending 预留。BiDi root handle 0 | [CDP leases](../src/browser/engine/cdp/wire/leases.rs)、[BiDi wire](../src/browser/engine/bidi/wire.rs) |
| 事件 | CDP 256 条/合计 8 MiB 已编码字节/最多两个关键消费者，单消息受 2 MiB 限制。BiDi 256 条/合计 1 MiB/单事件 64 KiB | [CDP events](../src/browser/engine/cdp/wire/events.rs)、[BiDi wire](../src/browser/engine/bidi/wire.rs) |
| 导航决定 | 32 个并发、4,096 个去重项、2 秒期限 | [policy](../src/browser/semantic/policy.rs) |
| BiDi 启动上下文与写入 | 128 活动项、深度 32；销毁标记只保留最近 128 个，更早的按销毁顺序淘汰。写入 3 秒。启动日志 64 KiB | [BiDi](../src/browser/engine/bidi)、[Firefox process](../src/browser/process/firefox.rs) |
| 截图 | viewport JPEG，宽高各不超过 1920 CSS px，base64 最多 512 KiB。完整响应另外受限 | [image](../src/browser/image.rs)、[v2 native](../src/browser/runtime/v2/native.rs) |
| 命名资料与文件 | 每命名空间 16 个资料。文件/暂存合计 16 项/128 MiB，单文件 32 MiB。读取块 64 KiB。完成文件保留 24 小时 | [profiles](../src/browser/profiles.rs)、[files](../src/browser/files.rs) |

回退前关闭会话并确认浏览器进程已退出，检查未完成的传输和需要保留的资料。出现 `browser_cleanup_pending` 时先核对进程归属和清理状态。相关实现见[资料](../src/browser/profiles.rs)和[文件格式](../src/browser/files/upload.rs)。

回退 Server 时先排空受影响 Core，再用目标版本的 `rdh-migrate activate-runtime-transactions ENV CORE_ROLE` 切换配套 Runtime 函数契约。`ENV` 是保存维护数据库连接的环境变量名。目标 Core 的 `check-storage CONFIG.json` 成功后再恢复服务。Gate、Core 工具目录与数据库函数按各自契约核对。
