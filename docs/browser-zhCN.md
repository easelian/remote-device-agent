# 在远程设备上操作网页

[English](browser.md) | 简体中文

通过已连接 RDH 的 AI 客户端，可以在受支持且已绑定的 Linux x86_64 设备上读取和操作网页，在同一个浏览器中人工登录，并取得受支持的文件。浏览器能力为预览功能，默认关闭。本指南适用于报告 `capabilities.browser.version = 1` 的 Agent，以及配套的 Gate、Core 和 Business 网页构建。模块职责和源码位置见[浏览器实现与维护](browser-implementation-zhCN.md)。

服务端需将 Core 的 `http.browser_user_url` 设为用户网站的 origin，在 Gate 的网页登录动作列表允许 `browser:control`，并应用包含 `device-browser` 用途的配套 Auth application-access 契约。Server 示例配置已包含这些设置；发布 Agent 不会部署配套服务。

远程浏览器仅供有效 Pro 期内的设备所有者使用，单次购买和订阅均可。所有者须在设备页和本地策略中开启浏览器。共享成员无权使用。会话需要启用 `experimental-browser-bidi` 的 Linux x86_64 Agent。将 `browser.capability_v2` 设为 `false` 会关闭会话。其他平台或构建报告 `platform_or_build_unsupported`。

## 启用浏览器

在受支持的 Linux 设备上安装 Chromium，或配置 Firefox 可执行文件。Agent 使用独立的浏览器资料目录启动选定的浏览器。

1. 正常运行 `rdh-agent`，按需完成设备绑定。终端会显示 `AI browser sessions` 和确切的 `Local browser policy` 路径；已绑定设备继续使用原身份。
2. 停止 Agent，编辑或新建策略文件。文件归 Agent 用户所有，权限设为 `0600`。保留其他设置，添加下方的 `browser` 对象。详见[本地策略文件](hardening.md#policy-file)。
3. 用 `executable` 指定 Chromium 的绝对路径，或按下表自动查找。Firefox 路径用 `firefox_executable` 指定。首次创建会话时检查浏览器能否启动。需要代理时设置[浏览器代理](browser-ai-interface-zhCN.md#经代理上网的设备)。
4. 重新运行同一个 `rdh-agent`。设备页面会显示浏览器未启用、不支持、未安装或已启用；AI 也可以读取 `device_info.capabilities.browser`。浏览器权限独立于文件和 shell 权限，不需要为此开启 shell 或通用文件写入。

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

## 限定可以打开的站点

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
- 默认设置下，被网页误导的 AI 仍然到得了你的内网。设备开了 shell 权限时，AI 不经过浏览器也到得了。

## 决定 shell 与浏览器能否同时提供

shell 权限和浏览器会话是两个独立的开关。设备两者都开时，网页上的文字可能误导 AI 去执行命令。不在沙箱里的命令以 Agent 用户的身份运行：它能读到浏览器会话保存的登录数据，能修改这个策略文件，也能不经站点规则直接访问你的网络。

`browser` 对象里的 `shell_coexistence` 表示你接受哪一种：

| 取值 | 含义 |
| --- | --- |
| `allow`（默认） | shell 和浏览器会话可以同时使用。 |
| `sandboxed_only` | 只有 shell 命令运行在[沙箱](hardening.md#shell-sandbox)里时，才在有 shell 的设备上提供浏览器会话。沙箱会对命令隐藏浏览器的存储和策略文件。 |
| `deny` | 设备有 shell 时不提供浏览器会话。 |

条件不满足时，shell 照常可用，浏览器报告 `shell_not_sandboxed` 或 `shell_enabled`。没有 shell 的设备不受影响。

两者都开时，Agent 启动会打印这意味着什么。`device_info.capabilities.browser.shell` 报告 shell 是否开着、是否在沙箱里，以及当前生效的取值。

要了解它的限度。取 `allow` 时，没有任何东西阻止被误导的 AI 执行命令。`sandboxed_only` 让命令够不到浏览器的存储和策略；`sandbox.network` 为 `true` 时，命令仍然能访问你的网络。

## 开始任务并核对结果

向 AI 指明设备、网站和任务，例如：“在测试设备上打开开发站点，读取待处理记录，并说明覆盖了哪些页面。”设备名称不唯一时，先确定目标设备。

`browser_do` 按顺序执行页面步骤。`browser_read` 读取页面、标签页、会话或诊断信息。`browser_see` 返回截图。`browser_files` 列出下载和一次性上传批准。详见[浏览器工具](browser-ai-interface-zhCN.md)。

使用 `allowed_operations` 限制本地操作时，允许 `browser_do` 还需同时允许 `browser_read`。人工接管与文件批准需要 `browser_human`。

当前支持普通文本框、原生单选下拉框、复选框、链接、按钮、页面滚动、标签页及受支持的 frame。日期、时间、颜色和滑块按值填写，值须符合该字段自身的格式，例如 `2026-03-04`、`09:30`、`#ff8800`、`7`。密码框不能由 AI 填写：这一步以 `browser_sensitive_input` 失败，文本不会发到页面。密码和验证码应在人工网页输入，不放进 AI 工具参数。

步骤按名称指定元素，例如“`Order C1` 那一行的 `Approve`”。描述对应多个元素时，回复列出候选，这一步不执行。每一步的回复说明页面的哪一部分发生了变化；某一步失败后，其后的步骤不再执行。一步的结果不明时，回复会标明，页面可能已经收到输入：先用 `browser_read` 确认页面状态，不要直接重复这一步。

读取可以只取页面的一部分，用 `find` 查找含有某段文字的各处，或用 `filter` 只读控件。长页面没有读完时，回复给出继续读取的方法；没有读全不能证明记录不存在。页面可能在读取期间发生变化，读取器不会把持续变化的网站冻结为同一时刻的快照。

画布或封闭 Shadow DOM 组件可先用 `browser_see` 截图，画面未变化时可使用一次 `{"at":[x,y]}` 定位。无法确认目标时请用户接管。

`browser_do` 是写操作，需要操作回执。集成客户端可在调用前用 `prepare_operation` 预留并保存操作 ID，以便响应丢失时查询同一次操作。省略 ID 时 Core 会自动准备。浏览器确认收到输入后，仍需检查网站上的业务结果。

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
- 临时资料在所属浏览器进程退出后清理。命名资料保留到明确删除，每个设备绑定最多十六份；浏览器资料、缓存与内存没有硬配额。
- 上传和下载共用暂存预算：单文件 32 MiB、合计 128 MiB、最多十六份。完成的下载保留 24 小时；已经使用的上传副本最迟保留到创建后 24 小时。关闭会话不删除已完成下载。
- 解绑确认后，待所属工作停止，再删除这个绑定的私有浏览器资料和暂存文件。无法确认清理时保留绑定记录及待处理状态，供重试；不影响其他绑定或已经保存到本地的文件。
- Agent 重启会丢弃未完成的下载和暂存的上传文件，不恢复会话或重放网站操作。清理待完成时，先确认所属浏览器进程已退出再复用资料。
- `.rdh-browser` 是 Agent 私有存储，文件读取、写入、列表、搜索和共享根配置均排除这个目录。名称匹配忽略大小写，Windows 还核对规范目录路径，拒绝短文件名别名。Shell 权限仍代表 Agent 所属操作系统账号的权限，这项排除不是 shell 沙箱，也不能隔离同一系统账号的直接访问。

源码职责见[浏览器实现与维护](browser-implementation-zhCN.md)。图片展示、任务续接、性能和人工体验需在目标 AI 客户端、操作系统及浏览器组合中分别验证。首次权限配置和浏览器安装目前需要在远程设备本地完成；网页已提供状态说明和已有会话入口。
