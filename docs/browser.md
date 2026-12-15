# Browser tasks and tools

English | [简体中文](browser-zhCN.md) · [README](../README.md)

[Setup](#enable-browser-sessions) · [Site policy](#choose-which-sites-may-be-opened) · [Human control](#sign-in-and-return-to-the-ai) · [Files](#keep-a-login-or-transfer-a-file) · [Tool reference](#browser-tools)

Use a remote browser to read websites, sign in yourself and let an AI client continue in the same session. This preview is off by default.

- Only the device owner with an active Pro pass or subscription can use the browser. Shared members cannot.
- Use an official Linux x86_64 release or build with `experimental-browser-bidi` on Linux x86_64. Default Cargo builds omit this feature. Check `device_info.capabilities.browser.available` and `reason`. A capability version of 1 alone does not establish availability.
- Unsupported builds report `platform_or_build_unsupported`. Setting `browser.capability_v2` to `false` disables sessions.

## Enable browser sessions

Install Chromium or configure a Firefox executable on the supported Linux device. The Agent launches the selected browser with a private profile.

1. Run `rdh-agent` normally and complete device binding if needed. Its terminal output shows `AI browser sessions` and the exact `Local browser policy` path. A bound device keeps its existing identity.
2. Stop the Agent. Edit or create the policy file owned by the Agent user with mode `0600`. Preserve other settings and add the `browser` object below. See [Hardening](configuration.md#policy-file).
3. Set `executable` to an absolute Chromium path or use automatic detection. Set `firefox_executable` for Firefox. The first session checks whether the browser can launch. See [Browser proxy](#browser-proxy) if needed.
4. Restart `rdh-agent`. As the owner, enable browser access on the [device page](https://rdh.easelian.com/devices).
5. Check `device_info.capabilities.browser.available`. If false, check `reason` and `v2.backends` for each browser. You do not need general file write or Shell permission.

This is a complete policy only when no other local settings are needed. The three optional features are disabled here; change each to `true` only when you want it:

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

Automatic detection checks these locations in order; an explicit `executable` must contain an actual absolute path, without environment-variable placeholders.

| Platform | Detection locations |
| --- | --- |
| Linux | `/usr/bin/chromium`, `/usr/bin/chromium-browser`, `/usr/bin/google-chrome`, `/opt/google/chrome/chrome` |

The Agent does not install a browser. Browser traffic uses the device network. Shared file roots do not restrict reachable websites.

## Browser proxy

Only Chromium uses this setting. For a device that requires a proxy, merge the `proxy` field into the existing `browser` object in the local version 1 policy. The browser does not use the Agent’s environment proxy settings.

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

Use an HTTP or SOCKS5 proxy with a host and port. Credentials are unsupported. `bypass` accepts up to 64 hosts, suffixes, addresses or ranges. Localhost always connects directly. Configure only a trusted proxy on the device, as browser traffic passes through it. Restart the Agent after editing.

Site checks still apply before navigation. If local resolution fails, the proxy can resolve names outside `bypass`. Direct destinations must resolve locally. Chromium can report `net::ERR_PROXY_CONNECTION_FAILED` if it cannot reach the proxy.

## Choose which sites may be opened

**Setting `private_networks` to `deny` currently disables all browser sessions (`browser_policy_unsupported`).**

By default a browser session opens any public site, sites on your private network and sites on the device itself. Addresses of cloud metadata services and link-local addresses (`169.254.0.0/16`, `fe80::/10`) are refused: a page has no ordinary reason to open them, and some clouds hand out credentials there. To change this, add a `sites` object to `browser` in the policy file:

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

| Field | Default | Meaning |
| --- | --- | --- |
| `public` | `allow` | What happens to a public site that no list names. With `deny`, only the sites in `allow` open. |
| `allow` | empty | The public sites that open when `public` is `deny`. It does not open private addresses. |
| `deny` | empty | Sites that are always refused. It takes precedence over every other field. |
| `private_networks` | `allow` | Setting `deny` disables browser sessions and reports `browser_policy_unsupported`. |
| `private_allow` | empty | Hosts that are exempt from `private_networks`, and from the refusal of metadata and link-local addresses. |

An entry is a host name (`example.com`), every host below a name (`*.example.com`, which does not include `example.com` itself), an address (`192.168.1.10`, `[fd00::1]`) or an address range (`10.0.0.0/8`). A range matches addresses written out in a URL, not names that resolve into it; to open a local site by name, list the name. An entry can end in a port (`localhost:3000`); without one it matches every port. Entries carry no scheme and no path. A list holds at most 256 entries, and the Agent does not start with an entry it cannot read. When the Agent starts, it prints the policy in effect.

The policy covers page navigation: the address the AI gives, links, forms, redirects, frames and new tabs. A refused address is reported to the AI as `browser_site_denied`, and a tab whose own navigation was refused shows `blocked: "site_policy"`. People who take over a session are held to the same policy.

Know its limits before relying on it:

- The navigation policy does not cover requests initiated by pages for images, scripts or `fetch`.
- The Agent checks the addresses it resolves. The browser can resolve a host again and receive a different address.
- With the default settings an AI that a page misleads can still reach your private network. If the device has shell permission, the AI can reach it without the browser.

## Decide whether a shell and browser sessions go together

Shell permission and browser sessions are separate switches. When a device has both, text on a web page can mislead the AI into running a command. A command outside a sandbox runs as the Agent's user: it can read the logins that browser sessions have stored, change this policy file, and reach your network without passing the site policy.

`shell_coexistence` in the `browser` object says what you accept:

| Value | Meaning |
| --- | --- |
| `allow` (default) | Shell and browser access can coexist. |
| `sandboxed_only` | Browser sessions are offered beside a shell only while shell commands run in the [sandbox](configuration.md#shell-sandbox). The sandbox hides the browser's storage and the policy file from them. |
| `deny` | Browser sessions are not offered while the device has a shell. |

When a shell conflicts with this policy, it remains available and the browser reports `shell_not_sandboxed` or `shell_enabled`. Devices without a shell are unaffected.

When the Agent starts with both enabled, it prints what that means. `device_info.capabilities.browser.shell` reports whether a shell is enabled, whether it is sandboxed, and the value in effect.

With `allow`, site policy does not restrict Shell commands. `sandboxed_only` keeps commands away from the browser's storage and the policy; with `sandbox.network` set to `true`, a command can still reach your network.

## Start and verify a task

Ask the assistant to name the device, open a site and report what it read. Check how much of the page was covered before concluding that a record is missing. For an ambiguous target, read the candidates first. For uncertain input, check the receipt and page before retrying.

If using `allowed_operations`, allow `browser_read` with `browser_do`, and `browser_human` for takeover and file approvals. Enter passwords and verification codes yourself during takeover.

## Sign in and return to the AI

Follow the takeover link in the tool reply or open the browser session from the device page. Sign in as the device owner. Opening the page does not take control.

Select **Take / reclaim control**. AI reads and actions pause. Click the remote page's text field before using the protected text input, then complete the supported login steps. The controls act only inside this browser viewport. Native OS dialogs, hardware security keys, biometric prompts and automatic CAPTCHA solving are not supported.

Before selecting **Return to AI**, inspect the pages and remove content that should remain private. Confirm that the page and related file metadata can be shared. Return to the original AI conversation and say “continue”; handing back control does not automatically wake a finished conversation. The AI should query the existing session and obtain fresh references.

If an input result is uncertain, the page stops further input. Use **Check browser status**, then explicitly reclaim control when permitted. Do not repeat uncertain input. **Close remote browser** closes the owned browser; it cannot undo requests the website already received.

## Keep a login or transfer a file

Sessions use temporary profiles by default. With `browser.persistent_profiles` enabled, supply `"profile":"work"` on an `open` step that creates a session to create or reuse a named profile. Use `browser_read` with `"what":"profiles"` to list profiles and `{"delete_profile":"work"}` to remove an unused profile.

With `downloads` enabled, supported HTTP document attachments appear in `browser_files` and **Browser files**. Save them from the authenticated page. Each download must have an explicit length, status 200 and no content compression. Blob and streaming downloads without a length are unsupported. File bytes are not returned to the AI.

With `uploads` enabled and `file_authorization` version 1 available, use `files_url` or select **Approve a file** from the session list. Confirm the destination site and the local file for one selection. The AI keeps browser control, gets the `file_grant_id` from `browser_files` and gives the file to a file input of the current main document with the `upload` step of `browser_do`. The grant expires ten minutes after creation and stays consumed if selection is uncertain. Selecting a file can start an upload immediately. A later form submission is a separate action.

## Limits and cleanup

- At most two sessions and eight tabs per session. Sessions close after ten idle minutes; disconnected sessions pause and close after the Agent's five-minute offline grace.
- Temporary browser profiles are removed when their owned processes stop. Named profiles persist until explicitly deleted; each device binding stores up to 16 for Chromium and 16 for Firefox. Profile/cache disk usage and browser memory do not have a hard quota.
- File staging allows 32 MiB per file, 128 MiB in total and sixteen entries shared by uploads and downloads. Completed downloads expire after 24 hours. Consumed upload copies expire no later than 24 hours after creation. Closing a session does not remove completed downloads.
- Confirmed unbinding removes this binding's private browser profiles and artifacts after owned work stops. If cleanup cannot be confirmed, unbinding remains pending and retains the binding record for retry. Other bindings and local downloads are unaffected.
- Restarting the Agent discards unfinished downloads and staged uploads. Sessions and website actions are not replayed. If cleanup is pending, verify that the owned browser processes have exited before reusing a profile.
- `.rdh-browser` is private Agent storage, excluded from file reads, writes, listings, searches and configured roots. Matching ignores case; Windows also checks normalized directory paths to reject short-name aliases. Shell permission still grants the Agent OS user's authority; this exclusion is not a shell sandbox or a boundary against that same OS account.

## Browser tools

All four tools require `device_id` from `list_devices`. Start with this `browser_read` call. Replace the ID before use.

```json
{"device_id":"YOUR_DEVICE_ID","what":"sessions"}
```

### Run steps with `browser_do`

The following examples omit `device_id`. To recover a write later, reserve an `operation_id` with `prepare_operation` before the call and check `get_operation_status` if the reply is lost.

```json
{"steps": [
  {"open": "https://shop.example/orders"},
  {"click": {"name": "Next page"}},
  {"click": {"name": "Approve", "in": "Order P07"}}
]}
```

A call runs up to 16 steps in order. The first failure stops the remaining steps.

| Parameter | Meaning |
| --- | --- |
| `steps` | Required list of steps |
| `session` | Session ID prefix. Omit for a single session or use `"new"` to create another with `open`. See [Sessions and tabs](#sessions-and-tabs) |
| `tab` | Switch to this tab before running the steps. See [Sessions and tabs](#sessions-and-tabs) |
| `read` | `changes` by default, `page` or `none`. See [Replies](#replies) |

### Step reference

Use one verb per step. Replace example addresses and references with actual values.

| Task | Step |
| --- | --- |
| Navigate | `{"open":"https://example.org"}`. Add `profile` or `browser` only when opening a session |
| Pointer | `click`, `hover` or `drag` with a target. Add `to` for drag. Click accepts `count: 2` or `button: "right"` separately |
| Form | `fill` or `paste` with `text`, `select` with `value`, `check` with optional `on`, `upload` with `grant` |
| Keyboard | `{"press":"Enter","on":"r41886"}`. Optional `modifiers` also work with click |
| Scroll or wait | `{"scroll":500}` with optional `in`, `{"wait":{"text":"Saved"}}` or `{"wait":{"url":"orders"}}` |
| Dialog or tab | `dialog` accepts `accept` or `dismiss`. `tab` accepts `new`, `close` or a tab ID |
| Control | `{"pause":true}`, `{"resume":true}` after handback, or `{"close":true}` |
| Remove saved profile | `{"delete_profile":"work"}`. Add `"browser":"firefox"` for Firefox |

### Targets

Use the reference from the previous reply, such as `"r41886"`, a screenshot position or a description.

A position `{"at":[x,y]}` with optional `"frame":"vfrm_…"` is single-use after `browser_see`. Only canvas or closed shadow components accept coordinate click, hover or drag. The frame must be at most 30 seconds old with unchanged viewport, scroll, image digest and visual revision. Use names or references on ordinary DOM controls.

| Field | Meaning |
| --- | --- |
| `name` | Control name or current value of an unnamed control. Omit with a unique role |
| `in` | Text in the same record, such as an order number |
| `role` | For example `button`, `link`, `textbox` or `text` for the text itself |
| `nth` | One-based position among remaining matches |

Match names exactly first, then ignore case, then try substrings. Use `in` or `role` to distinguish candidates. After a redraw, a reference must still identify a unique element with the same kind, name and record. Read again on `browser_stale_reference`.

### Replies

`changed:` shows new references. `(no visible change)` means the browser accepted the action without visible changes. Check the site before repeating it. A ✗ marks the failing step. A dialog stops later steps until `dialog` or `close`. For `unknown`, check the receipt and page. For `browser_sensitive_input`, pause for the user.

### Sessions and tabs

Without a session, `open` creates one. Otherwise it navigates the current tab. For separate logins pass `"session":"new"` at the call level. Each session has a separate browser process and window. With multiple sessions select one or expect `browser_session_ambiguous`. `browser_read` with `what: "sessions"` or `what: "tabs"` can list across sessions.

A new tab becomes active. Use its ID or unique prefix to switch. `browser_read` and `browser_see` can inspect another tab without switching. Switching tabs or returning from human control resets diagnostics.

### `browser_read` page and diagnostics

```json
{"find": "Order G1500"}
```

| Parameter | Meaning |
| --- | --- |
| `what` | `page` by default, `tabs`, `sessions`, `profiles`, `console`, `network`, `styles` or `performance` |
| `find` | Keep matching text |
| `filter` | `interactive` for controls, `viewport` for the visible area, `text` with `find` for controls and the smallest matching text elements with refs. `changes` shows added and removed lines since the last complete read of this tab or `(unchanged since last read)`. Diagnostics accept `errors` for console or `failed` for network |
| `more` | Continue from the previous `more:` value |
| `max_chars` | MCP accepts 500–64,000. Pages default to 20,000 with a floor of 1,024. Console and network default to 4,000 |
| `session` | As for `browser_do`, except `"new"` |
| `tab` | Read a page without switching. Diagnostics use only the active tab |

The first line is the title and address. If more content remains, use the continuation on the last line, for example `more: <value> (42% read)`.

Use `console` or `network` and pass an entry ID in `find` to inspect errors. Use `styles` with `find` to check a covered element and `performance` to inspect load timing. Diagnostics may include private URLs and error text.

### `browser_see` screenshots

Use optional `session` and `tab` to capture a viewport for canvas or visual tasks.

### `browser_files` and approval

List downloads and one-use approvals. Signed-in users can read or delete files and cancel downloads on the file page. Supply the approved `file_grant_id` as `grant` on `upload`. Selection alone may send content. See [File transfer](#keep-a-login-or-transfer-a-file).
