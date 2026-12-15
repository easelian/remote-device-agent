# 浏览器任务与工具

[English](browser.md) | 简体中文 · [README](../README-zhCN.md)

[启用浏览器](#启用浏览器) · [站点策略](#限定可以打开的站点) · [人工接管](#人工登录与交回-ai) · [文件传输](#保留登录与传输文件) · [工具参考](#浏览器工具)

在远程设备上打开网页，需要登录时由你接管，再让 AI 客户端在同一会话中继续。此预览功能默认关闭。

- 仅有效 Pro 期内的设备所有者可用，单次购买和订阅均可。共享成员无权使用。
- 使用官方 Linux x86_64 发布版，或在 Linux x86_64 构建时启用 `experimental-browser-bidi`。Cargo 默认构建不含此功能。核对 `device_info.capabilities.browser.available` 和 `reason`，仅凭能力版本为 1 无法判断是否可用。
- 不支持的构建会报告 `platform_or_build_unsupported`。将 `browser.capability_v2` 设为 `false` 会禁用会话。

## 启用浏览器

在受支持的 Linux 设备上安装 Chromium，或配置 Firefox 可执行文件。Agent 使用独立的浏览器资料目录启动选定的浏览器。

1. 正常运行 `rdh-agent`，按需完成设备绑定。终端会显示 `AI browser sessions` 和确切的 `Local browser policy` 路径；已绑定设备继续使用原身份。
2. 停止 Agent，编辑或新建策略文件。文件归 Agent 用户所有，权限设为 `0600`。保留其他设置，添加下方的 `browser` 对象。详见[本地策略文件](configuration-zhCN.md#策略文件)。
3. 用 `executable` 指定 Chromium 的绝对路径，或按下表自动查找。Firefox 路径用 `firefox_executable` 指定。首次创建会话时检查浏览器能否启动。需要代理时见[浏览器代理](#浏览器代理)。
4. 重新启动 `rdh-agent`。以所有者身份在[设备页](https://rdh.easelian.com/devices)开启浏览器权限。
5. 检查 `device_info.capabilities.browser.available`。若为 false，查看 `reason` 与 `v2.backends` 中各浏览器的状态。浏览器操作不需要通用文件写入或 Shell 权限。

下面的完整策略适用于没有其他本地设置的情况。三个可选功能均关闭，需要时分别改为 `true`；已有策略文件只合并 `browser` 字段，不覆盖其他设置。

```json
{
  "version": 1,
  "browser": {
    "enabled": true,
    "persistent_profiles": false,
    "downloads": false,
    "uploads": false
  }
}
```

自动查找按下列顺序检查文件。显式配置 `executable` 时应填写实际绝对路径，不使用环境变量占位符。

| 平台 | 自动查找位置 |
| --- | --- |
| Linux | `/usr/bin/chromium`、`/usr/bin/chromium-browser`、`/usr/bin/google-chrome`、`/opt/google/chrome/chrome` |

Agent 不会自动安装浏览器。浏览器请求使用远程设备的网络，共享文件目录不限制可访问的网站。

## 浏览器代理

仅 Chromium 使用此设置。设备需要代理时，请把 `proxy` 字段合并到本地版本 1 策略已有的 `browser` 对象中。浏览器不使用 Agent 的环境代理设置。

```json
{
  "version": 1,
  "browser": {
    "enabled": true,
    "proxy": {
      "server": "http://10.0.0.1:3128",
      "bypass": [".corp.example", "10.0.0.0/8"]
    }
  }
}
```

使用含主机和端口的 HTTP 或 SOCKS5 代理，不支持认证。`bypass` 最多接受 64 项主机、后缀、地址或网段。本机地址始终直连。代理可能接触浏览器的网络流量，请在本机设置可信代理，修改后重启 Agent。

导航前仍会执行站点检查。本机解析失败时，代理可解析 `bypass` 之外的主机。直连目标必须能在本地解析。代理不可达时 Chromium 可能返回 `net::ERR_PROXY_CONNECTION_FAILED`。

## 限定可以打开的站点

**当前将 `private_networks` 设为 `deny` 会关闭所有浏览器会话（`browser_policy_unsupported`）。**

默认情况下，浏览器会话可以打开任何公网站点、内网站点和设备本机上的站点。云元数据服务的地址和链路本地地址（`169.254.0.0/16`、`fe80::/10`）会被拒绝：网页没有正常理由去打开它们，而有些云会在那里发放凭证。要改变这些规则，在策略文件的 `browser` 下加一个 `sites` 对象：

```json
{
  "version": 1,
  "browser": {
    "enabled": true,
    "sites": {
      "public": "allow",
      "allow": ["*.example.org", "intranet.example.com"],
      "deny": ["*.bank.example"],
      "private_networks": "allow",
      "private_allow": ["localhost:3000", "wiki.corp", "192.168.10.0/24"]
    }
  }
}
```

| 字段 | 默认 | 含义 |
| --- | --- | --- |
| `public` | `allow` | 没有被任何名单提到的公网站点如何处置。设为 `deny` 后，只有 `allow` 里的站点能打开。 |
| `allow` | 空 | `public` 为 `deny` 时可以打开的公网站点。它不放行内网地址。 |
| `deny` | 空 | 永远拒绝的站点，优先于其他所有字段。 |
| `private_networks` | `allow` | 设置为 `deny` 时不提供浏览器会话，设备报告 `browser_policy_unsupported`。 |
| `private_allow` | 空 | 不受 `private_networks` 限制的主机，同时也豁免对元数据和链路本地地址的拒绝。 |

每一项可以是主机名（`example.com`）、某个名字之下的所有主机（`*.example.com`，不含 `example.com` 自身）、地址（`192.168.1.10`、`[fd00::1]`）或网段（`10.0.0.0/8`）。网段只匹配直接写在 URL 里的地址，不匹配解析到该网段的主机名；要按名字放行一个内网站点，就写这个名字。每一项可以带端口（`localhost:3000`），不带端口时匹配所有端口。不写协议和路径。每个名单最多 256 项；有读不懂的项时 Agent 拒绝启动。Agent 启动时会打印当前生效的规则。

规则管的是页面导航：AI 给出的地址、链接、表单、重定向、frame 和新标签页。被拒的地址向 AI 报告为 `browser_site_denied`；标签页自身的导航被拒时，它会带上 `blocked: "site_policy"`。人工接管会话时受同样的规则约束。

依赖它之前要了解它的限度：

- 导航策略不覆盖页面自行发起的图片、脚本和 `fetch` 请求。
- Agent 按本机解析到的地址判断。浏览器再次解析主机名时可能得到不同的地址。
- 默认设置下，被网页误导的 AI 仍可访问内网。设备开了 shell 权限时，AI 也可以通过 Shell 访问内网。

## 决定 shell 与浏览器能否同时提供

shell 权限和浏览器会话是两个独立的开关。设备两者都开时，网页上的文字可能误导 AI 去执行命令。不在沙箱里的命令以 Agent 用户的身份运行：它能读到浏览器会话保存的登录数据，能修改这个策略文件，也能不经站点规则直接访问你的网络。

`browser` 对象里的 `shell_coexistence` 表示你接受哪一种：

| 取值 | 含义 |
| --- | --- |
| `allow`（默认） | shell 和浏览器会话可以同时使用。 |
| `sandboxed_only` | 只有 shell 命令运行在[沙箱](configuration-zhCN.md#shell-沙箱)里时，才在有 shell 的设备上提供浏览器会话。沙箱会对命令隐藏浏览器的存储和策略文件。 |
| `deny` | 设备有 shell 时不提供浏览器会话。 |

条件不满足时，shell 照常可用，浏览器报告 `shell_not_sandboxed` 或 `shell_enabled`。没有 shell 的设备不受影响。

两者都开时，Agent 启动会打印这意味着什么。`device_info.capabilities.browser.shell` 报告 shell 是否开着、是否在沙箱里，以及当前生效的取值。

取 `allow` 时，站点策略无法阻止 AI 通过 Shell 执行命令。`sandboxed_only` 隔离命令与浏览器的存储和策略文件；`sandbox.network` 为 `true` 时，命令仍然能访问你的网络。

## 开始任务并核对结果

可以让 AI “在测试设备上打开开发站点，列出待处理记录，并说明读到了哪一页”。未读完整页时不能断定某条记录不存在。目标不明确时先查看候选，输入结果不明时先核对回执和页面。

配置 `allowed_operations` 时，`browser_do` 需要同时允许 `browser_read`。人工接管和文件批准需要 `browser_human`。密码和验证码请在接管后自行输入。

## 人工登录与交回 AI

使用工具回复中的接管链接，或从设备页打开浏览器会话。需要以设备所有者身份登录。只打开页面不会取得控制权。

点击“接管 / 重新接管”后，AI 的读取和动作暂停。先点击远程页面中的文本框，再使用受保护的文本输入完成支持的登录步骤。输入只作用于这个浏览器视口；操作系统对话框、硬件安全密钥、生物识别窗口和自动解决 CAPTCHA 不受支持。

交回前检查网页，移除不应披露的内容，确认页面及相关文件元数据可以分享，再点击“交回 AI”。回到原 AI 对话说“继续”；交回操作不会自动唤醒已经结束的对话。AI 应查询原会话并取得新引用。

输入结果不确定时，页面会停止后续输入。先点击“查询浏览器状态”，在允许时明确重新接管，不重复不确定的输入。“关闭远程浏览器”关闭所属浏览器，不能撤回网站已经收到的请求。

## 保留登录与传输文件

会话默认使用临时资料。启用 `browser.persistent_profiles` 后，在新会话的 `open` 步骤中指定 `"profile":"work"` 可以创建或复用命名资料。用 `browser_read` 的 `"what":"profiles"` 列出资料，用 `{"delete_profile":"work"}` 删除未在使用的资料。

启用 `downloads` 后，受支持的 HTTP 文档附件会出现在 `browser_files` 和“浏览器文件”页面中，可在登录后的页面保存到本地。附件必须明确声明长度、状态码为 200、没有内容压缩；Blob 和无长度流式下载尚不支持。文件字节不返回给 AI。

启用 `uploads` 且设备声明 `file_authorization` 版本 1 可用时，通过 `files_url` 或会话列表选择“批准文件使用”。确认目标站点和本地文件，批准一次选择。AI 保留控制，从 `browser_files` 取得 `file_grant_id`，用 `browser_do` 的 `upload` 步骤把文件交给当前主文档的文件输入框。授权创建后十分钟到期，选择结果未知也不恢复次数。选择文件可能立即上传，之后提交表单是另一个动作。

## 限制与清理

- 最多两个会话，每个会话最多八个标签页。十分钟无活动后关闭；设备断连后暂停，超过 Agent 的五分钟离线宽限后关闭。
- 临时资料在所属浏览器进程退出后清理。命名资料保留到明确删除，每个设备绑定下 Chromium 和 Firefox 各最多 16 份；浏览器资料、缓存与内存没有硬配额。
- 上传和下载共用暂存预算：单文件 32 MiB、合计 128 MiB、最多十六份。完成的下载保留 24 小时；已经使用的上传副本最迟保留到创建后 24 小时。关闭会话不删除已完成下载。
- 解绑确认后，待所属工作停止，再删除这个绑定的私有浏览器资料和暂存文件。无法确认清理时保留绑定记录及待处理状态，供重试；不影响其他绑定或已经保存到本地的文件。
- Agent 重启会丢弃未完成的下载和暂存的上传文件，不恢复会话或重放网站操作。清理待完成时，先确认所属浏览器进程已退出再复用资料。
- `.rdh-browser` 是 Agent 私有存储，文件读取、写入、列表、搜索和共享根配置均排除这个目录。名称匹配忽略大小写，Windows 还核对规范目录路径，拒绝短文件名别名。Shell 权限仍代表 Agent 所属操作系统账号的权限，这项排除不是 shell 沙箱，也不能隔离同一系统账号的直接访问。

## 浏览器工具

四个工具都需要 `list_devices` 返回的 `device_id`。先用 `browser_read` 查看会话，请将示例中的设备 ID 替换为实际值。

```json
{"device_id":"YOUR_DEVICE_ID","what":"sessions"}
```

### 用 `browser_do` 执行步骤

下文示例省略 `device_id`。需要追踪写操作时，调用前用 `prepare_operation` 预留 `operation_id`。响应丢失时用 `get_operation_status` 查询。

```json
{"steps": [
  {"open": "https://shop.example/orders"},
  {"click": {"name": "Next page"}},
  {"click": {"name": "Approve", "in": "Order P07"}}
]}
```

步骤按顺序执行，某一步失败后，其后的步骤不再执行。一次调用最多 16 步。

| 参数 | 含义 |
|---|---|
| `steps` | 必填，步骤列表 |
| `session` | 会话 ID 的开头几位。只有一个会话时省略。`"new"` 让 `open` 步骤在已有会话之外再开一个，见[会话与标签页](#会话与标签页) |
| `tab` | 标签页 ID。步骤在这个标签页里执行，它不是当前标签页时先切换过去，见[会话与标签页](#会话与标签页) |
| `read` | `changes`（默认）、`page` 或 `none`，见[回复](#回复) |

### 步骤

每步使用一个动词。引用和地址请替换为实际值。

| 任务 | 步骤 |
| --- | --- |
| 导航 | `{"open":"https://example.org"}`。仅新建会话时可加 `profile` 或 `browser` |
| 指针 | `click`、`hover` 或 `drag` 指定目标。拖动时用 `to` 指定终点。点击可选 `count: 2` 或 `button: "right"`，二者不能同时用 |
| 表单 | `fill` 或 `paste` 配合 `text`，`select` 配合 `value`，`check` 可加 `on`，`upload` 配合 `grant` |
| 键盘 | `{"press":"Enter","on":"r41886"}`。可选 `modifiers` 也适用于点击 |
| 滚动或等待 | `{"scroll":500}` 可加 `in`，等待使用 `{"wait":{"text":"Saved"}}` 或 `{"wait":{"url":"orders"}}` |
| 对话框或标签页 | `dialog` 取 `accept` 或 `dismiss`。`tab` 取 `new`、`close` 或标签页 ID |
| 控制 | `{"pause":true}` 暂停，用户交还后用 `{"resume":true}` 恢复，`{"close":true}` 关闭 |
| 删除命名资料 | `{"delete_profile":"work"}`。Firefox 资料加 `"browser":"firefox"` |

### 目标

目标有三种写法。

**引用**是字符串，取自上一次回复中方括号里的内容，例如 `"r41886"`。

**截图坐标**是对象 `{"at": [x, y]}`（可选 `"frame": "vfrm_…"`），在调用 `browser_see` 取得截图后使用一次，仅对 `<canvas>` 或闭合 Shadow DOM 组件放行 `click`、`hover` 或 `drag`。帧在 30 秒内且视口、滚动位置、截图摘要和视觉修订号均未变化时有效；普通 DOM 控件拒绝坐标点击并提示改用名称或引用。

**描述**是对象：

| 字段 | 含义 |
|---|---|
| `name` | 控件的名称，即回复中冒号后面的文字。写了 `role` 时可以省略：页面上只有一个这种角色的元素时直接取它，否则列出候选。控件没有名称时，用它当前的值，例如没有标签的编辑区里已有的文字 |
| `in` | 控件所在记录中的文字，例如表格行里的订单号 |
| `role` | 角色，例如 `button`、`link`、`textbox`。`text` 表示要的是页面上的这段文字本身，而不是同名的控件，例如双击待办事项的文字来编辑它 |
| `nth` | 仍有多个匹配时取第几个，从 1 开始 |

名称按完全相同、忽略大小写、包含的顺序匹配。用 `in` 或 `role` 区分候选。重绘后，引用必须仍能按类型、名称和所在记录唯一定位。出现 `browser_stale_reference` 时重新读取页面。

### 回复

`changed:` 给出新引用。`(no visible change)` 表示动作已送达但没有可见变化，重试前先核对网站结果。✗ 标出失败步骤。弹出对话框会中止后续步骤，先执行 `dialog` 或 `close`。结果为 `unknown` 时核对回执和页面。出现 `browser_sensitive_input` 时暂停并请求人工接管。

### 会话与标签页

`open` 步骤在没有会话时打开一个会话，已有会话时在当前标签页打开地址。任务需要两套互不相干的登录状态时，给调用加上 `"session": "new"`，`open` 会另开一个会话。此后有多个会话，每次调用都要用 `session` 指明其中一个，否则以 `browser_session_ambiguous` 失败。`browser_read` 的 `what: "sessions"` 列出所有会话，`what: "tabs"` 不带 `session` 时列出所有会话的标签页，这两种读取都不需要指明会话。每个会话是一个独立的浏览器进程，有自己的窗口。

新标签页自动成为当前页，可用 ID 或唯一前缀切换。`browser_read` 和 `browser_see` 可读取其他标签页而不切换。切换标签页或用户交回控制权后，诊断记录重新开始。

### `browser_read`：读页面

```json
{"find": "Order G1500"}
```

| 参数 | 含义 |
|---|---|
| `what` | `page`（默认）、`tabs`、`sessions`、`profiles`、`console`、`network`、`styles` 或 `performance` |
| `find` | 只读包含这段文字的部分 |
| `filter` | 读页面时：`interactive` 只列可操作的控件，`viewport` 只列视口内的内容，`text` 与 `find` 同用，除控件外还列出包含这段文字的最小元素并给出引用，`changes` 只返回相对该标签页上一次完整读取增删的行（保留新元素的引用，未变化时返回 `(unchanged since last read)`）。读控制台时：`errors`。读网络时：`failed` |
| `more` | 上一次回复末尾 `more:` 后面的值，接着读下一页 |
| `max_chars` | MCP 范围为 500～64,000。页面默认 20,000，小于 1,024 时按 1,024 处理。控制台和网络默认 4,000 |
| `session` | 同 `browser_do`，但不接受 `"new"` |
| `tab` | 读这个标签页而不切换过去。只对读页面有效：控制台、网络、样式和页面加载只有当前标签页的 |

回复的第一行是标题和地址，之后是页面内容。内容没有读完时，最后一行是 `more: <值> (42% read)`。

用 `console` 或 `network` 配合 `find` 中的条目 ID 查看错误。用 `styles` 和 `find` 检查控件遮挡，用 `performance` 查看加载耗时。诊断可能包含私有网址和错误原文。

### `browser_see`：截图

可选参数有 `session` 和 `tab`。返回当前标签页或 `tab` 指定的标签页的截图，用于画布和只能靠视觉判断的内容。

### `browser_files` 与文件授权

`browser_files` 列出可用下载和一次性上传批准。登录用户在文件页面读取或删除文件、取消下载。`upload` 步骤的 `grant` 参数填写用户批准的 `file_grant_id`，选择文件时站点就可能收到内容。详见[文件传输](#保留登录与传输文件)。
