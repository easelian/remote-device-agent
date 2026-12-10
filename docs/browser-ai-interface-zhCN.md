# 面向 AI 的浏览器接口

这份文档说明 AI 操作浏览器时使用的三个操作：`browser_do`、`browser_read` 和 `browser_see`。它们取代原来的十四个 `browser_*` 操作，目标是让 AI 用更少的调用、读更少的字节完成同样的任务，并且不会操作到错误的元素。

文档先给出接口，再说明目前已实现的范围和测量结果。

## 设计取舍

- **一次调用完成一件事。** 打开页面、填三个字段、提交，是一次 `browser_do`，不是五次往返。
- **按名字定位。** 步骤可以直接写“`Order C1` 那一行的 `Approve`”，不需要先读页面取引用。
- **不替调用方猜。** 描述对应多个元素时返回候选，一个都不点。
- **每一步都说明后果。** 回复里写出这一步改变了页面的哪一部分，不需要再读一次来确认。
- **回复是文本。** 一行一个元素，没有 JSON 外壳，也不重复请求里已有的内容。
- **调用里没有会话状态。** 只有一个会话时不用写会话，任何调用都不带 `control_epoch`。

站点策略、沙箱、人工接管和文件批准仍在下层生效，这三个操作只是它们之上的入口。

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

结果不确定的步骤会注明“可能已生效，也可能没有”，这时应先读页面再决定下一步。会话不会因此停住。

密码等敏感输入框不能由 `fill` 填写，这一步以 `browser_sensitive_input` 失败，文本不会发到页面。这时用 `{"pause": true}` 把浏览器交给用户输入，Server 会在回复末尾给出用户接手的链接。

除 `text` 外，结果还有三个供程序使用的字段：`session_id`、`steps_done`，以及失败时的 `failed`（步骤序号、错误码、是否已发出）。步骤失败时调用本身仍然成功返回，失败写在 `text` 和 `failed` 里；只有参数不合法或指定的会话不存在时，调用才按失败返回。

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
| `what` | `page`（默认）、`tabs`、`sessions`、`console`、`network`、`styles` 或 `performance` |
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

## 已实现的范围

这三个操作在 Agent 中实现，并已加入设备策略可以允许的操作列表。Server 的 `tools/list` 向 MCP 客户端提供这三个工具和 `browser_files`；Server 一侧的行为见 Server 仓库的 `contracts/browser/front-zhCN.md`。Agent 从连接上只接受这三个操作、`browser_files`，以及登录用户页面使用的 `browser_human`（人工接管、文件读取和文件批准）。被取代的旧操作已经从 Agent 删除：按旧名称调用得到“未知操作”，本地策略的 `allowed_operations` 列出旧名称时策略文件无法加载。以下部分还没有完成：

| 尚未完成 | 现状 |
|---|---|
| 诊断的缺口 | 没有交互延迟（INP）；诊断日志只跟随当前标签页，不保留请求体，也不保留成功请求的响应体。Firefox 会话没有诊断日志与 CSS 规则来源 |
| 文件列表 | 仍通过 `browser_files`，它保留在工具列表中 |
| 可用的平台 | 会话运行时只在带 `experimental-browser-bidi` 构建的 Linux x86_64 Agent 中编译。策略启用 `browser.enabled` 后三个操作即可用；`capability_v2` 默认开启，只有策略把它设为 `false` 时才关闭。其他平台和构建的 Agent 报告 `reason: "platform_or_build_unsupported"`，不通告任何浏览器操作，Server 以 `browser_unavailable` 拒绝。这些平台的进程监督和私有存储代码仍然编译，但没有调用方 |
| 删除文件和取消下载 | 没有对应的步骤，只能由用户在文件页面上操作 |
| 下载进行中的读取 | 点击触发下载后，默认的 `read: "changes"` 会等到下载结束。下载较慢时给这次调用加上 `read: "none"` |
| 拒绝内网的站点策略 | 策略中 `private_networks` 为 `deny` 时，Agent 不提供浏览器会话（`reason: "browser_policy_unsupported"`）。这种策略要求核对浏览器实际连上的地址，这项核对原先只有已删除的 v1 运行时实现 |

实现位于 [front.rs](../src/browser/runtime/v2/front.rs)。每个步骤转换为 [v2.rs](../src/browser/runtime/v2.rs) 中的会话操作执行。这些会话操作沿用旧操作的名称（`browser_observe`、`browser_act`、`browser_wait` 等），但只在 Agent 内部按名称调用，不能从连接上到达。站点策略、人工接管和文件批准在会话操作及其下层生效。`browser_do` 需要回执，`browser_read` 和 `browser_see` 不需要。

设备策略用 `allowed_operations` 限制操作时，允许 `browser_do` 必须同时允许 `browser_read`：步骤按页面内容定位，回复里也带页面内容，所以不允许读取的策略同样不允许操作。`browser_see` 只需要它自己。

`upload` 步骤只做了参数检查，还没有在真实浏览器上验证。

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

浏览器启动时自己发出的几类请求（校对时间、取安全浏览密钥、预连接搜索引擎、查询搜索功能是否可用）已经用启动参数关闭。品牌版 Chrome 启动时还会向 `accounts.google.com` 查询一次已登录的账号，目前没有找到能关闭它的开关。

## 测量

[场景测试](../tests/browser_scenarios.rs)中的 `front_pool` 在 24 个场景页面上各执行一个任务，每个任务是一次 `browser_do` 调用，再加一次关闭会话的调用。断言有三项：所有步骤都执行了，站点收到的写入与任务要求一致，回复中包含结果文字。第 25 个任务 `confirm` 用五次调用检查浏览器对话框的处理。同一文件中的 `front_diagnostics` 在一个会出错的页面上检查诊断日志和第二个会话。

```bash
RDH_BROWSER_EXECUTABLE=/opt/google/chrome/chrome cargo test --features experimental-browser-bidi --test browser_scenarios front_pool -- --ignored --nocapture
```

设置 `RDH_SCENARIO_ONLY=pager,wizard` 只运行列出的场景，设置 `RDH_SCENARIO_DUMP` 把每个任务的回复写入文件。

2026-11-22 在调试构建下的结果如下。旧操作一行来自当时的 `scenario_pool` 测试，它用旧操作走同样 24 个场景，并额外检查过期引用，所以调用次数高于完成任务所需的最少次数。旧操作删除后，这个测试已一并删除，这一行不能再复现。

| | 调用次数 | 回复字节 |
|---|---|---|
| 旧操作（已删除的 `scenario_pool`） | 124 | 57,172 |
| 新接口（`front_pool`） | 48 | 10,304 |

### 与 agent-browser 的对比

2026-11-23 在同一台机器、同一个 Chrome 上，用 agent-browser 0.44.0 完成 `front_pool` 的同样 24 个任务。[对比脚本](../tests/fixtures/browser-scenarios/compare_agent_browser.py)按熟悉该工具的 AI 的做法调用它：先取一次 `snapshot -i`，把这次快照里能定位的步骤放进一个 `batch`，页面变了再取快照，最后取一次快照查看结果。本项目用发布构建。两边轮流各运行三次，各取合计耗时居中的一次。

| | agent-browser | 本项目 |
|---|---|---|
| 完成的任务 | 24 / 24 | 24 / 24 |
| 调用次数 | 123 | 24 |
| 回复字节 | 688,330 | 10,362 |
| 回复字节（不含 1500 行的 `big`） | 42,071 | 10,177 |
| 工具耗时合计 | 17.5 秒 | 11.6 秒 |
| 单个任务耗时中位数 | 344 毫秒 | 316 毫秒 |

两列是 2026-11-24 把 agent-browser 从 0.43.0 更新到 0.44.0 之后一起重测的数字。三次运行中，agent-browser 的合计耗时在 17.5 到 18.1 秒之间，本项目都是 11.6 秒。0.43.0 在同一天测得的数字与此相同，新版本没有改变这 24 个任务的结果。当天上午本项目是 11.6 秒：之后加上的“等页面上的移动停下来再读变化”让每一步多一次查询，24 个任务合计多约 0.1 秒。当天的修改之前本项目是 14.9 秒、中位数 466 毫秒。本项目的回复字节在各次运行之间相差几十字节，取决于页面的变化落在哪一步。同一台机器在不同时刻测出的耗时会相差 0.3 秒左右：当天上午的提交上午测得 14.5 秒，晚上重测是 14.8 秒。所以比较两个版本或两个工具时，要把它们放在一起轮流运行，不能拿相隔几小时的数字相减。

读这张表要注意三点：

- **耗时只算工具本身。** AI 每次调用还要付出一次模型往返，通常以秒计，所以实际完成任务的时间主要取决于调用次数。
- **agent-browser 的合计耗时里有 5 秒是脚本造成的**：`xframe` 任务里对跨站点 iframe 中的文字执行 `wait --text` 会等到超时。去掉这个任务，合计是 12.1 秒对 11.3 秒。
- **本项目每个任务都新开一个会话**，会话的第一步要启动浏览器，约 0.15 秒；Agent 进程启动后的第一个会话约 0.8 秒，表中 `recycle` 的 1.0 秒就是这种情况。

### 真实站点上的对比

2026-11-24 用两个工具各做一遍 12 个真实站点上的任务，站点是 Bootstrap 文档、MUI 文档、TodoMVC、the-internet、维基百科、DataTables、一个演示网店和 books.toscrape。任务和两边的做法在[对比脚本](../tests/fixtures/browser-scenarios/compare_real_sites.py)里：agent-browser 每一步先取 `snapshot -i`，按名称（不区分大小写）找到引用再操作，同名元素取第一个，最后取一次快照看结果；本项目把一个任务的步骤放进一次 `browser_do`，同名元素被判为歧义时，再调用一次并写上 `nth`。

| | agent-browser | 本项目 |
|---|---|---|
| 完成的任务 | 11 或 12 / 12 | 12 / 12 |
| 调用次数 | 73 到 78 | 17 |
| 回复字节 | 356,662 到 387,493 | 35,040 到 48,921 |

- 表里是同一天多次运行的范围。agent-browser 有时完成全部 12 个，有时没完成网店结账：脚本点了“加入购物车”后取快照、再点“购物车”，请求还没返回时购物车页是空的。本项目在点击之后等请求的应答，除一次因时间预算超时外都完成，那次的原因已经修掉，见下一节表里“统计请求”一行。
- 本项目字节数的上限来自 MUI 对话框页那一次加载超过 8 秒，回复因此附上了整页内容。
- 此前的版本里 agent-browser 另有两个任务记为没完成，那是对比脚本的问题，不是工具的问题，已经改掉：
  - MUI 的按钮在它的快照里是大写的 “OPEN SIMPLE DIALOG”（页面用样式把文字转成了大写），脚本原来按大小写精确匹配。现在不区分大小写。
  - 网店里同意条款的勾选框在它的快照里没有名称，只有提示 `name:termsofservice`。脚本现在对这一个控件按提示去找，这是读快照的 AI 会做的事。
- 本项目有 5 个任务多用了一次调用，都是因为页面上有同名元素：Bootstrap 的折叠面板、MUI 的下拉框和自动完成、the-internet 的两个 Delete 按钮、网店里三本书各自的“加入购物车”。
- 本项目的字节里有 22,300 是维基百科和图书站两个任务最后附上的整页内容。
- 耗时没有列出：两边都由站点的响应时间决定，每个任务 3 到 10 秒，差别在运行间的波动之内。
- 这组数字依赖外部站点，站点改版后会变。可离线重复的是下一节的用例。

### 真实站点上遇到的问题与离线用例

在真实站点上遇到的问题都按页面结构重建成本机提供的测试页面，由 `tests/browser_scenarios.rs` 里的 `front_real` 和 `front_plain` 断言，不需要网络：

```bash
RDH_BROWSER_EXECUTABLE=/opt/google/chrome/chrome cargo test --locked --features experimental-browser-bidi --test browser_scenarios front_real -- --ignored
```

| 问题 | 遇到的站点 | 测试页面 | 断言 |
|---|---|---|---|
| 打开对话框后，回复是整页导航，对话框被截掉 | Bootstrap、MUI | `real-dialog.html`、`layer.html` | 回复含对话框的按钮，不含导航链接 |
| 对话框在遮罩淡入之后才出现，读变化时还没有它 | Bootstrap | `real-dialog.html` | 打开对话框的那一步就列出其中的按钮 |
| 抽屉滑入途中被读成在视口之外 | MUI | `real-dialog.html` | 抽屉里的按钮不带 `offscreen` |
| `body` 的类被样式规则用来显示菜单时，菜单仍要列出 | 移动端导航的常见写法 | `layer.html` | 回复含菜单里的链接 |
| 正文区域带 `tabindex=-1`，里面的文字全被当成它的名称 | MUI | `real-docs.html` | 整页内容里有正文的文字 |
| 一句话被脚本拆成几个文本节点，按文字查找找不到 | MUI（React） | `real-docs.html` | `find` 整句能找到，变化里也是整句 |
| 几万个代码高亮节点之后的控件，按角色找不到 | MUI | `real-docs.html` | 按 `role` 加 `nth` 点到下拉框 |
| 同名控件的候选完全相同，无法选择 | Bootstrap、MUI | `real-docs.html`、`layer.html` | 候选注明序号和所在标题 |
| 标题本身就是那个按钮时，标题取成了它自己 | Bootstrap 折叠面板 | `real-docs.html` | 取前一个标题 |
| 候选列表后面附了整页内容 | Bootstrap、MUI | `real-docs.html` | 回复不含 `--- page` |
| 点 `Close` 点到了一段含 “closed” 的说明 | the-internet | `real-docs.html` | 报 `browser_target_not_found` |
| 点击后跳到的文档还没到达，被读成空页面 | 维基百科 | `real-docs.html` 加 `/drip/` | 回复里有新页面的内容 |
| 等不到的文字有时报成截止错误 | the-internet | `real-docs.html` | 报 `browser_condition_timeout` |
| `nth` 按搜索的每一页分别计数，靠后的序号找不到 | 本机的 `big` 页面 | `big.html` | 按 `role` 加 `nth` 点到第 990 个按钮 |
| 输入框被裁掉、藏在滑块里的滑条，`fill` 报不可操作 | MUI | `real-docs.html` | `fill` 之后页面显示新的值 |
| 树的条目被当成一个名称包含全部子项的可点击元素，且没有引用 | w3.org 的 ARIA 示例 | `real-widgets.html` | 条目的角色是 `treeitem`，名称只有自己的文字，点击后展开 |
| 被禁用的翻页链接报成“找不到” | datatables.net | `real-widgets.html` | 报 `browser_not_actionable`，并写明它被禁用 |
| 单选框都自称 “Radio button”，真正的标签写在旁边，按标签找不到 | formy-project.herokuapp.com | `real-widgets.html` | 按旁边的文字勾选到对应的单选框 |
| 只靠鼠标事件拖动的元素不能作为 `drag` 的两端 | jqueryui.com | `real-widgets.html` | `drag` 之后页面显示 “Dropped!” |
| 整个表单放在一个列表项里，里面的字段拿不到引用，无法操作 | demowebshop.tricentis.com 的结账页 | `real-widgets.html` | 按名称填写列表项里的字段成功，300 个选项的下拉框有引用 |
| 点击触发的请求还没返回就执行了下一步，加入购物车后看到的购物车是空的 | demowebshop.tricentis.com | `real-widgets.html` 加 `/slow/` | 点击那一步的变化里有请求返回后才写上的文字 |
| 第一个匹配项太大、放不进一次读取时，整次查找返回空 | demowebshop.tricentis.com、MUI | `real-widgets.html` | 同上一行的填写：查找越过表单所在的大列表项 |
| 面板被隐藏而不是被移除时，报成没有可见变化 | jqueryui.com 的对话框 | `real-widgets.html` | 报有内容被移除 |
| 输入框被隐藏、由标签画成按钮的单选框不能勾选 | jqueryui.com 的 checkboxradio | `real-widgets.html` | `check` 之后页面显示 “City: rome” |
| 页面一直加载不完，打开它的调用超过期限后失败，会话也没了 | ant.design、mui.com | `real-slowload.html` 加 `/slow/` | 打开在 8 秒后返回，回复注明没加载完并附上页面，会话可以继续用 |
| `select` 在组件库自己搭的下拉上失败 | MUI、Angular Material | `real-widgets.html` | 按选项名称选中；选项不存在时报 `browser_value_rejected` 并写明缺哪个选项 |
| 由另一个元素命名（`aria-labelledby`）的控件，在长页面上拿不到引用 | radix-ui.com 的 Select | `real-docs.html` | 排在 3 万个元素之后的选项按名称点到 |
| 按下鼠标就打开、盖在按钮上、抬起鼠标才选中的下拉 | radix-ui.com 的 Select | `real-widgets.html` | `select` 按选项名称选中 |
| 只渲染可见行的列表，滚动框没有名称也没有角色，无法滚动 | material.angular.dev 的虚拟滚动、react-virtualized | `real-virtual.html` | 对列表里的一行执行 `scroll`，列表滚到第 400 行 |
| 用普通 `div` 做行的列表里，每行的同名按钮无法用 `in` 区分 | 同上 | `real-virtual.html` | 按行里的文字点到第 402 行的按钮 |
| 点击同时向别的站点发了统计请求，请求被代理拦住，每一步白等 2 秒 | the-internet（Optimizely） | `real-widgets.html` 加 `/slow/` | 向另一个站点发 3 秒才返回的请求时，这一步在 1.5 秒内返回 |
| 长页面上找一行要读三遍，每遍都很慢 | 本机的 `big` 任务 | `big.html` | `front_pool` 的 `big` 任务（只验结果，不验耗时） |

“等不到的文字”和“读三遍”两项是条件竞争和耗时，离线用例只能确认行为正确，不能保证每次都重现原来的失败。

一次点击、填写或选择的 60 毫秒里有两段等待。操作之前隔 20 毫秒取两次元素的位置，位置不变才操作。操作之后等 20 毫秒再读页面的变化；页面在这 20 毫秒里又变了，就再等 20 毫秒。

在长页面上按名称找一个元素，页面脚本每次最多看 5000 个节点，没找到就接着往下看。`big` 任务的页面有 2000 行、约 16000 个节点，第 1500 行要到第三次才看到，整个任务约 490 毫秒；加快查找之前是约 670 毫秒。

页面脚本每次调用都整段发给浏览器重新解析，所以它的大小直接影响每一步的耗时：一个任务有五十多次这样的调用。构建时由 `build.rs` 去掉脚本里的整行注释、空行和缩进（约 8.2 万字节减到 6.2 万），源文件不变。带注释时，脚本从 8.1 万字节涨到 8.2 万字节，每次调用就从 1.17 毫秒变成 1.43 毫秒。

各类调用在发布构建下的耗时：打开会话约 150 毫秒，在已有会话里打开地址约 10 毫秒，读页面约 8 毫秒，点击并返回页面变化约 60 毫秒，截图约 60 毫秒。

会话打开原来要约 0.8 秒，其中 0.6 秒是 Chromium 在新的主目录里重建字体缓存。现在 Agent 把本进程第一个浏览器生成的字体缓存保存在内存里，写入之后每个会话的主目录，见 [process.rs](../src/browser/process.rs) 中的 `fonts` 模块。
