# 面向 AI 的浏览器接口

`browser_do` 执行步骤，`browser_read` 读取页面和诊断，`browser_see` 截图，`browser_files` 列出下载和上传批准。启用条件见[浏览器指南](browser-zhCN.md)。工具参数以 Server 仓库的 `contracts/mcp/v1/tools-list.json` 为准。

同一次调用可按顺序打开页面、填写和提交。目标不唯一时，Agent 返回候选并停止。输入成功只表明浏览器处理了该步骤。确认付款、保存或提交结果时，还需核对目标记录或站点回执。

以下示例只列出设备侧参数。通过 MCP 调用四个工具时均需指定 `device_id`。`browser_do` 还接受 `operation_id`。

## `browser_do`：执行一串步骤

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
| `session` | 会话 ID 的开头几位。只有一个会话时省略。`"new"` 让 `open` 步骤在已有会话之外再开一个，见[多个会话](#多个会话) |
| `tab` | 标签页 ID。步骤在这个标签页里执行，它不是当前标签页时先切换过去，见[多个标签页](#多个标签页) |
| `read` | `changes`（默认）、`page` 或 `none`，见[回复](#回复) |

### 步骤

每个步骤是一个对象，恰好包含下表中的一个动词。

| 步骤 | 作用 |
|---|---|
| `{"open": 地址}` | 没有会话时打开一个会话，否则在当前标签页打开该地址。新开会话时可加 `"profile": 名称` 创建或复用命名持久化资料，可加 `"browser": "chromium"` 或 `"firefox"` 选择浏览器 |
| `{"click": 目标}` | 点击。加 `"count": 2` 是双击，加 `"button": "right"` 是右键点击（两者不能同时用）；可加 `"modifiers": ["Alt"\|"Control"\|"Meta"\|"Shift"]` 组合修饰键 |
| `{"hover": 目标}` | 悬停 |
| `{"fill": 目标, "text": 文本}` | 把输入框的内容替换为文本 |
| `{"paste": 目标, "text": 文本}` | 在隔离脚本环境构造 `ClipboardEvent('paste')` 投递到可编辑控件（可选 `"html": 富文本`，仅接受无属性的常用格式标签），不读写设备系统剪贴板；若页面未拦截默认行为则按原生输入插入纯文本 |
| `{"select": 目标, "value": 值}` | 选择下拉项。原生的 `<select>` 按选项的 `value` 选；组件库自己搭的下拉（`role="combobox"` 加一组 `option`）按选项的名称选，做法是点开下拉再点那个选项 |
| `{"check": 目标, "on": true}` | 勾选或取消勾选，`on` 省略时为勾选 |
| `{"press": 键名, "on": 目标}` | 在目标上按键（如 `Enter`、`Space`、`Delete`、`Home`、`End`、`PageUp`、`PageDown`、方向键或单个字母数字键），可加 `"modifiers"` 发送快捷键组合，系统剪贴板快捷键会被拒绝 |
| `{"scroll": 像素, "in": 目标}` | 纵向滚动，一步最多 100000 像素。省略 `in` 时滚动整个页面。`in` 可以是任何元素：它自己不能滚动时，滚动的是包住它的那个列表，例如写列表里的某一行 |
| `{"drag": 目标, "to": 目标}` | 拖到另一个元素上。两端只在可拖放的元素里找：带 `draggable="true"` 的元素可以作为起点，也可以作为落点；声明了放置角色或 `ondrop` 的元素只能作为落点。由脚本跟着鼠标移动的元素也可以拖：带 jQuery UI、Angular CDK、react-draggable 或 react-beautiful-dnd 标记的元素是起点，它们标出的放置区是落点，这种拖动是按下、移动、松开，不经过浏览器自己的拖放 |
| `{"upload": 目标, "grant": 授权}` | 把用户批准的文件交给文件输入框 |
| `{"wait": {"text": 文本}}` | 等到页面出现这段文字。也可写 `{"url": 片段}` |
| `{"dialog": "accept"}` | 回答浏览器对话框，或写 `"dismiss"` |
| `{"tab": "new"}` | 新开标签页。`"close"` 关闭当前标签页，其他值是要切换到的标签页 ID |
| `{"delete_profile": 名称}` | 删除未在使用中的命名持久化资料（可加 `"browser": "firefox"` 删除 Firefox 资料） |
| `{"pause": true}`、`{"resume": true}` | 把浏览器交给人，或从人手里收回 |
| `{"close": true}` | 关闭会话 |

### 特殊的输入框和可点击的元素

- **日期、时间、颜色和滑块**：`fill` 直接给它们赋值，滑块的输入框被裁掉、由周围的元素画出来时也一样，页面会收到与用户操作相同的 `input` 和 `change` 事件。值的写法是日期 `YYYY-MM-DD`、时间 `HH:MM`、颜色 `#rrggbb`、滑块为范围内的数字。值不合适时步骤以 `browser_value_rejected` 失败，字段不变。
- **只读的输入框**：`fill` 以 `browser_not_actionable` 失败，但可以 `click`，例如点开页面自己的日期选择器。
- **正在移动的元素**：滑入的面板、展开中的菜单里的元素，等它停下来再操作，最多等 1 秒。1 秒后仍在移动的元素以 `browser_not_actionable` 失败。
- **不是控件却能点击的元素**：带 `onclick`、不小于 0 的 `tabindex` 或手形光标的元素在读页面时标为 `inferred`，可以按名称 `click`、`hover` 或对它 `press`。中间有自己按钮的卡片，点击落在卡片上不属于那个按钮的位置。
- **只用脚本绑定了点击事件的元素**：没有上述任何标志时，读页面只把它当作文字，但仍然可以按文字点击。描述里的 `name` 找不到控件时，改为寻找包含这段文字的最小元素并把它当作目标，回复里它的角色是 `inferred`。这段文字必须占该元素文字的大部分：元素的文字不超过它的三倍长，或不比它多出 20 个字符。只是顺带提到这段文字的段落不算。这种寻找只在描述没有写 `role`、且这一步只有一个目标时进行（`drag` 的两端不适用）。
- **用普通容器做行的列表**：按钮或链接和几个字单独放在同一个父元素里时，这几个字算作它所在的记录，可以用 `in` 指定是哪一行的按钮。
- **自称没有用处的勾选框和单选框**：框没有 `label`，和几个字单独放在同一个父元素里时，这几个字算作它所在的记录，读页面时写在它上面一行；`check` 按这几个字也能找到它，即使它用 `aria-label` 给自己起了别的名字。
- **藏在标签后面的勾选框和单选框**：组件库把输入框裁掉、把它的 `label` 画成按钮时，`check` 和 `click` 点在标签上，浏览器把这次点击转给输入框。
- **没有标签的勾选框和单选框**：名称取紧跟在它后面的文字，例如 `<input type="checkbox"> 记住我` 的名称是“记住我”。后面紧跟的是一个只含文字、没有关联其他字段的 `label` 或 `span` 时，取它的文字。
- **自己没有文字的链接和按钮**：名称取它里面第一个带 `aria-label` 或 `title` 的元素的说明，例如用带 `title` 的方块画出的箭头。
- **只包着一张图片的链接或按钮**：只列一行，名称是图片的 `alt`，图片不再单独列出。
- **外观由伪元素画出的按钮**：例如用 `::after` 画的“×”，可以正常点击。
- **被弹出层盖住的字段**：`fill` 给日期、滑块等赋值时也要求字段没有被遮挡。页面自己的日期选择器弹出后盖住下面的字段时，先在日期框上按 `Escape` 关掉它。
- **只含一个链接或按钮的列表项和表格行**：写成一行，链接地址直接写在这一行上，不再另起一行记录头。
- **图片**：可以按 `alt` 文字 `hover` 或 `click`。悬停后由样式规则显示出来的内容（例如图片下的说明）算作这一步的变化。
- **可点击容器的名称**：只取容器自己的文字，不含里面的链接和按钮的文字。只包着一个同名链接或按钮的菜单项不单独列出，目标就是里面的控件。
- **给字段命名的 `label`**：不作为可点击元素另列一行，它的文字就是字段的名称。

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

名称的匹配分三级：完全相同、仅大小写不同、包含。只要上一级有匹配，就不看下一级。同一级中有适合这个动词的元素时只取它们：`check` 取勾选框、单选框和开关，`select` 取下拉框和列表框，`fill` 取各种输入框。然后，同一级中既有控件又有 `inferred` 元素时只取控件：同名的 `inferred` 元素通常是包着这个控件的容器，或控件内部的一段文字。此后仍有多个匹配而没有 `nth` 时，这一步失败，回复列出候选：

```
✗ 1 click: browser_target_ambiguous — narrow it with "in", "role" or "nth"
5 match
  button "Approve" in "Order P06"
  button "Approve" in "Order P07"
```

候选的写法完全相同时，每一行改为注明它是第几个、在哪个标题下面、是否在视口之外，例如 `nth 2: button "Details" under "Shipped" (offscreen)`。

目标存在但被禁用时，这一步以 `browser_not_actionable` 失败，下一行写明哪个元素被禁用，而不是报找不到。

用描述定位的步骤会等待：目标还没出现，或页面正在重绘时，最多重试 4 秒。因此大多数情况下不需要显式的 `wait` 步骤。

### 回复

回复的 `text` 字段是给 AI 读的全部内容：

```
1 open http://shop.example/orders (session c92c99)
2 click button "Next page"
  changed:
  heading: Orders
  <tr> Order P06
    button [r9bf91]: Approve
  <tr> Order P07
    button [r9bf92]: Approve
  text: Page 2
3 click button "Approve" in "Order P07"
  (no visible change)
```

- 每个步骤占一行，行首是步骤序号。
- `changed:` 下面是这一步改变的页面部分，带有可用于下一次调用的引用。
- `(no visible change)` 表示动作已送达，但页面上看不出变化。
- `(something was removed from the page; nothing else changed)` 表示这一步只让页面上的内容消失了，例如删除了一行，或把一块面板隐藏了。
- 最后一步改变了页面、却无法单独列出变化时，回复末尾在 `--- page` 之后附上整页内容。`open`、切换标签页、回答对话框、`wait`，以及跳转到另一个文档的点击都属于这种情况。
- `read` 为 `page` 时总是附上整页，为 `none` 时不附页面内容。
- 某一步因为匹配到多个元素而失败时，回复列出候选，不再附整页内容。
- 输入触发了发往页面自己站点的脚本请求（`fetch` 或 XHR）时，先等这些请求收到应答再读变化，最多等 2 秒。发往别的站点的请求不等，例如统计和埋点。加入购物车、保存表单这类操作的结果因此写在这一步下面，下一步也不会抢在应答之前执行。
- 页面上有东西正在滑入或淡入时，例如先淡入遮罩再出现的对话框、滑出的抽屉，先等它停下来再读变化，最多等 0.7 秒。只变颜色的过渡、不会结束的动画、按钮按下时的水波纹不等。
- 打开对话框的页面通常还会改动包住整个页面的元素：给 `body` 加一个类、禁止它滚动，或者把其余部分标为 `aria-hidden`。这类改动不让里面的内容显示出新东西，所以不算作变化，回复里只列对话框本身。给 `body` 加的类如果被某条样式规则用来显示或隐藏别的元素，仍然按整页变化处理。

失败的步骤以 `✗` 开头，后面是错误码和处理建议，再后面一行写明没有执行的步骤：

```
✗ 2 click: browser_not_actionable — the element is hidden, disabled or covered right now; browser_read with what "styles" and find says what covers it
not run: 3–4
```

某一步的结果为 `unknown` 时，输入可能已经生效。先核对操作回执和页面状态。Agent 仅在控制权与输入状态允许时尝试恢复会话。用户接管、对话框未关闭或仍有待处理输入时可能保持暂停。

`fill` 遇到密码等敏感输入框时返回 `browser_sensitive_input`，不会发送文本。用 `{"pause": true}` 请求用户接管。Core 配置接管地址时会在回复末尾附上链接。

Agent 在内部结果中提供 `text`、`steps_done`、会话标识和失败详情。Core 向 MCP 客户端返回页面操作文本。步骤失败时检查文本中的 `✗` 和未执行步骤。使用原操作 ID 恢复时，Core 返回结构化回执，里面没有页面正文。

### 浏览器对话框

页面弹出 `alert`、`confirm` 或 `prompt` 时，引起它的那一步立即结束，回复写出对话框的类型和文字，其后的步骤不执行：

```
2 click button "Delete" in "Order D1"
  a confirm dialog opened: "Delete order D1?" — answer it with {"dialog":"accept"} or {"dialog":"dismiss"}
not run: 3–3
```

对话框打开期间，除 `dialog` 和 `close` 之外的步骤都立即以 `browser_dialog_open` 失败。下一次调用以 `dialog` 步骤开头，其后的步骤照常执行。

### 页面出的问题

步骤执行期间页面出现的问题，直接写在这一步下面，不需要另外查询：

```
2 click button "Save order"
  problems:
    n6 500 POST /fail fetch 2ms 214B — {"error":"limit exceeded"}
    c7 error Uncaught (in promise) TypeError: order is not saved (http://shop.example/app.js:17:26)
```

- 列出的问题有三种：没有被捕获的脚本错误、`console.error` 的输出、失败或状态码不低于 400 的请求。被页面自己取消的请求和缺少的 `favicon.ico` 不列出。
- 状态码不低于 400 的请求，行尾破折号之后是服务器响应内容的开头，最多 160 个字符。响应还没有收完时，这个请求留到下一次报告，只等一次。
- 每个问题只报告一次。读页面期间才出现的问题写在 `--- page` 之前，行首不缩进。两次调用之间出现的问题不算在任何一步头上，写在下一次回复的开头，以 `before these steps` 一行引出。
- 方法、地址（不计查询串）和结果都相同的失败请求合并成一行，行尾列出其余几条的编号，例如 `(and 2 more like it: n8 n9)`。
- 一步最多列 5 个，其余只给数量。
- 行首的 `n6`、`c7` 是条目编号，用 `browser_read` 可以查到这一条的全部内容，见[控制台和网络](#控制台和网络)。

### 页面打不开

页面的文档已经到达、却被广告或统计脚本拖着一直加载不完时，`open` 等 8 秒后按当前内容返回，这一步的行尾注明 `it had not finished loading`，会话保留，页面可以照常读取和操作。调用的期限更短时，在期限之前返回。

`open` 失败时，错误码下面一行是原因：浏览器给出的网络错误（例如 `net::ERR_CONNECTION_REFUSED`），或者 `the host name leads to no address`（域名解析不到地址，此时请求没有发出）。站点策略拒绝的地址仍然报 `browser_site_denied`。

```
✗ 1 open: browser_navigation_failed (it may or may not have taken effect; read the page to check)
  net::ERR_CONNECTION_REFUSED
```

### 多个标签页

一个会话里有若干标签页，其中一个是当前标签页，步骤在它上面执行。

- **步骤打开了新标签页**：点击 `target="_blank"` 的链接或页面调用 `window.open` 之后，当前标签页自动变为新打开的那个，这一步下面注明怎样回去，回复末尾附上新标签页的内容：

  ```
  1 click link "Open report"
    (no visible change)
    a new tab opened and is worked on now; go back with {"tab":"7419bb"}
  --- page
  Report — http://shop.example/report
  ```

- **标签页 ID**：回复里只写开头 6 位，同一会话内有重复时多写几位。传入时写这几位或完整的 ID 都可以。
- **切换**：`{"tab": ID}` 步骤，或者给整次调用加 `tab` 参数。`{"tab": "new"}` 打开空白标签页，`{"tab": "close"}` 关闭当前标签页。
- **不切换而读取**：`browser_read` 和 `browser_see` 的 `tab` 参数读另一个标签页的页面或截图，当前标签页不变。
- **页面自己关闭了当前标签页**：下一步之前自动改到剩下的第一个标签页，并在回复里注明。
- **列出**：`browser_read` 的 `what: "tabs"`，当前标签页以 `*` 标记。有多个会话而没有指明会话时，按会话分组列出全部标签页。

诊断日志只跟随当前标签页，切换标签页后重新开始。新标签页是在打开之后才成为当前标签页的，所以它加载期间的问题不在日志里。

一个会话最多 8 个标签页。

### 多个会话

`open` 步骤在没有会话时打开一个会话，已有会话时在当前标签页打开地址。任务需要两套互不相干的登录状态时，给调用加上 `"session": "new"`，`open` 会另开一个会话。此后有多个会话，每次调用都要用 `session` 指明其中一个，否则以 `browser_session_ambiguous` 失败。`browser_read` 的 `what: "sessions"` 列出所有会话，`what: "tabs"` 不带 `session` 时列出所有会话的标签页，这两种读取都不需要指明会话。每个会话是一个独立的浏览器进程，有自己的窗口。

### 引用

回复里方括号中的字符串是引用，例如 `[r9bf91]`，可以直接作为步骤的目标。引用代表的是它给出时的那个元素：元素的种类、名称，以及所在行或卡片的文字。

- 页面没有重绘时，引用直接使用。
- 页面重绘之后，浏览器里原来的元素已经不在，这时按引用代表的三项内容重新查找。恰好找到一个完全相符的元素时，步骤照常执行，并在这一步注明 `(was [旧引用], now [新引用])`。
- 找不到相符的元素，或者有多个元素无法区分时，步骤以 `browser_stale_reference` 失败，并说明引用原来代表什么。例如翻页后同一行换成了另一个订单，原订单的引用不会落到新订单上。
- 输入框里的值不算在内，所以填过值的输入框仍是同一个元素。

每个会话记住最近给出的 4000 个引用的含义。切换标签页、用户接手之后，引用仍按上面的规则查找。

## `browser_read`：读页面

```json
{"find": "Order G1500"}
```

| 参数 | 含义 |
|---|---|
| `what` | `page`（默认）、`tabs`、`sessions`、`profiles`、`console`、`network`、`styles` 或 `performance` |
| `find` | 只读包含这段文字的部分 |
| `filter` | 读页面时：`interactive` 只列可操作的控件，`viewport` 只列视口内的内容，`text` 与 `find` 同用，除控件外还列出包含这段文字的最小元素并给出引用，`changes` 只返回相对该标签页上一次完整读取增删的行（保留新元素的引用，未变化时返回 `(unchanged since last read)`）。读控制台时：`errors`。读网络时：`failed` |
| `more` | 上一次回复末尾 `more:` 后面的值，接着读下一页 |
| `max_chars` | 这一页的字符上限，默认 20000，小于 1024 时按 1024 处理 |
| `session` | 同 `browser_do`，但不接受 `"new"` |
| `tab` | 读这个标签页而不切换过去。只对读页面有效：控制台、网络、样式和页面加载只有当前标签页的 |

回复的第一行是标题和地址，之后是页面内容。内容没有读完时，最后一行是 `more: <值> (42% read)`。

### 控制台和网络

`what` 为 `console` 或 `network` 时，读的是当前标签页的诊断日志：页面写到控制台的内容，以及页面发出的请求。

```
network: 3 of 4 requests since http://shop.example/orders loaded (3 failed, 1 pending)
n2 404 GET /missing.js script net::ERR_ABORTED
n5 404 GET /favicon.ico other 2ms 177B
n6 500 POST /fail fetch
```

- 第一行是总数。列表只包含当前文档加载以来的条目，从请求该文档的那一条开始，包括它之前的重定向。
- 网络的一行依次是编号、状态码、方法、地址、资源类型、耗时和大小。与页面同源的地址只写路径。没有收到响应的请求，状态码的位置是 `✗`（失败）或 `…`（进行中）。
- 控制台的一行依次是编号、级别、文字的第一行、来源位置，连续重复的输出合并为一行并注明次数。
- `find` 是条目编号时，返回这一条的全部内容：控制台条目是完整文字，包括调用栈；网络条目是完整地址、状态、耗时、大小、发起请求的脚本位置、请求头和响应头；状态码不低于 400 的请求还有响应体的开头。
- `find` 是其他文字时，只列包含它的条目。`filter` 为 `errors`（控制台）或 `failed`（网络）时只列出问题。
- `max_chars` 默认 4000。放不下时保留最新的条目，并注明省略了多少条。这两种读取不支持 `more`。

日志的范围和限制：

- 从 `open` 步骤开始记录，所以第一个页面加载时的问题也在内。每个标签页最多保留 200 行控制台输出和 300 个请求，超出后丢弃最早的。
- 名称中含有 `cookie`、`auth`、`token`、`key`、`session`、`csrf` 等字样的请求头和响应头，只保留名称，不保留值。
- 请求体不保留。响应体只保留一种：状态码不低于 400、且不是文档本身的请求，保留开头 2000 个字符，因为服务器通常在这里说明失败原因。成功的响应不保留，所以登录等接口正常返回的令牌不在日志里。
- 响应体要等请求结束后才能取到。页面没有读完响应、响应超过 16 kB，或者不是文本时，没有响应体。
- 控制权每次交回 AI 时日志重新开始，所以用户接手期间以及之前的内容都读不到。切换标签页后，日志也从新标签页重新开始。
- 只记录顶层文档的控制台输出，以及标签页主进程发出的请求。跨站点 iframe 里的输出和请求不在其中。
- 页面在短时间内向控制台输出大量对象时，日志会中断，并在下一次调用时重新开始，中断期间的内容丢失。

### 样式

`what` 为 `styles` 时，`find` 必填，是元素上的文字。回复说明带有这段文字的元素画在哪里、是什么样子、点击能不能落到它上面：

```
styles: 1 element with the text "Hidden offer"
button "Hidden offer" — 200×40 at 8,151 in a 1280×633 viewport; covered at its centre by div "Notice"
  background-color: rgb(239, 239, 239); border: 2px outset rgb(0, 0, 0); color: rgb(0, 0, 0); cursor: default; display: inline-block; font-family: Arial; font-size: 13.3333px; opacity: 0.5; padding: 1px 6px; text-align: center
```

- 每个元素的第一行是标签、名称、大小、在视口中的位置，以及元素中心点的情况：在最上层、被哪个元素盖住、在视口之外，或者不占空间。步骤以 `browser_not_actionable` 失败时，这一行说明原因。
- 第二行是计算后的样式，共 22 个属性：显示与定位（`display`、`visibility`、`opacity`、`pointer-events`、`position`、`z-index`、`overflow`、`transform`）、文字（`font-family`、`font-size`、`font-weight`、`line-height`、`text-align`、`color`）、盒子（`margin`、`padding`、`border`、`border-radius`、`box-shadow`、`background-color`）和 `cursor`。取值是 CSS 初始值的属性不列出，宽和高已在第一行。
- 文字按包含关系匹配，区分大小写。最多说明前 3 个匹配的元素。
- Chromium 会话额外读取原生无障碍状态与 CSS 规则来源：元素在无障碍树中被忽略时写出 `accessibility: ignored (...)` 及原因（如 `ariaHiddenSubtree`、`inertSubtree`）；`display: none`、非默认 `visibility` 或 `pointer-events` 写出匹配的样式表行号或行内规则（`rules:`），以及祖先节点遗传下来的阻塞规则（`ancestor +N:`）。

### 页面加载

`what` 为 `performance` 时，回复是当前文档加载过程的摘要，数据来自诊断日志，不接受其他参数：

```
performance: http://shop.example/orders
document: first byte after 120ms, parsed after 480ms, loaded after 1.3s
requests: 43, 2 failed, 1 pending, 1.2MB received
slowest:
  n12 200 GET /api/items fetch 890ms 12.0kB
largest:
  n7 200 GET /hero.jpg image 610ms 640.0kB
paint: first content after 310ms, largest content after 1.1s (img "Autumn sale")
layout shift: 0.12 in 3, the largest 0.08 after 2.3s (div#banner)
long tasks: 2 totalling 380ms, the longest 210ms after 1.2s
```

- `document` 一行的时间从请求文档算起，包括之前的重定向。
- `slowest` 和 `largest` 各列 5 个请求，编号可以用 `what: "network"` 查看详情。
- `paint` 一行是首次内容绘制（FCP）和最大内容绘制（LCP）的时间，括号里是最大内容所在的元素。
- `layout shift` 一行是累积布局偏移（CLS）的分数、偏移次数，以及最大的一次偏移发生的时间和移动的元素。用户输入后 500 毫秒内的偏移不计入。
- `long tasks` 一行是阻塞主线程超过 50 毫秒的任务：个数、总时长、最长一个的时长和开始时间。
- 后三行由页面里一段固定的只读脚本取得，时间从文档开始加载算起。脚本读的是浏览器已经记下的数据，所以不需要在加载前做准备。页面正被对话框挡住时取不到，回复里会说明。

## `browser_see`：截图

可选参数有 `session` 和 `tab`。返回当前标签页或 `tab` 指定的标签页的截图，用于画布和只能靠视觉判断的内容。

## `browser_files` 与文件授权

`browser_files` 列出可用下载和一次性上传批准。登录用户在文件页面读取或删除文件、取消下载。`upload` 步骤的 `grant` 参数填写用户批准的 `file_grant_id`，选择文件时站点就可能收到内容。详见[文件传输](browser-zhCN.md#保留登录与传输文件)。

## 设备策略与回执

本地 `allowed_operations` 需要列出所用的工具名。`browser_do` 要求同时允许 `browser_read`。人工接管与文件批准使用内部的 `browser_human`。站点策略和控制权检查适用于每次调用。

`browser_do` 使用操作回执。提交有外部影响的步骤前可用 `prepare_operation` 预留编号。响应丢失后用 `get_operation_status` 查询原编号，避免重复提交。

### 经代理上网的设备

浏览器不读取系统或环境变量里的代理设置。必须经代理才能上网的设备，由设备所有者在本机策略的 `browser.proxy` 里写明：

```json
{"browser": {"proxy": {"server": "http://10.0.0.1:3128", "bypass": [".corp.example", "10.0.0.0/8"]}}}
```

- `server` 是 `http://主机:端口` 或 `socks5://主机:端口`，不能带用户名和密码。需要认证的代理目前不支持。
- `bypass` 里的主机直接连接，不经过代理，最多 64 项，可以写主机名、`.后缀`、地址或网段。本机地址始终直接连接。
- 这项设置只能写在设备本机的策略里，AI 和 Server 都不能设置：代理能看到浏览器加载的全部内容。
- 站点策略照常在请求发出前判断：拒绝名单里的站点、直接写出的元数据地址不会到达代理。
- 设置了代理时，本机解析不到的域名交给代理解析，不再报“域名解析不到地址”。本机能解析的域名仍然按解析出的地址检查。`bypass` 里的主机不交给代理，解析不到就报错。
- 代理连不上时，`open` 的失败原因是 `net::ERR_PROXY_CONNECTION_FAILED`。
- 目前只对 Chromium 生效。
