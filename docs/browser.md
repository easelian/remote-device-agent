# Browser tasks on a remote device

English | [简体中文](browser-zhCN.md)

Use a connected AI client to read and interact with websites from a supported Linux x86_64 device, sign in through the same remote browser, and retrieve supported files. This preview feature is disabled by default. This guide applies to Agent builds reporting `capabilities.browser.version = 1` and the matching Gate, Core and Business web builds. The [implementation guide](browser-implementation-zhCN.md) maps the implementation to its source modules.

For Server operators, set Core's `http.browser_user_url` to the user website's
origin, allow `browser:control` in Gate's web actions, and apply the matching Auth
application-access contract with the `device-browser` purpose. The Server example
configurations contain these settings. The Agent release does not deploy the
matching services.

Only the device owner with an active Pro pass or subscription can use the browser. Enable it on the device page and in the local policy. Shared members have no browser access. A session requires a Linux x86_64 Agent built with `experimental-browser-bidi`. Setting `browser.capability_v2` to `false` disables sessions. Other builds report `platform_or_build_unsupported`.

## Enable browser sessions

Install Chromium or configure a Firefox executable on the supported Linux device. The Agent launches the selected browser with a private profile.

1. Run `rdh-agent` normally and complete device binding if needed. Its terminal output shows `AI browser sessions` and the exact `Local browser policy` path. A bound device keeps its existing identity.
2. Stop the Agent. Edit or create the policy file owned by the Agent user with mode `0600`. Preserve other settings and add the `browser` object below. See [Hardening](hardening.md#policy-file).
3. Set `executable` to an absolute Chromium path or use automatic detection. Set `firefox_executable` for Firefox. The first session checks whether the browser can launch. Configure [browser proxy settings](browser-ai-interface-zhCN.md#经代理上网的设备) locally if needed.
4. Start the same `rdh-agent` again. In the device page, the browser status explains whether it is disabled, unsupported, missing or enabled. Your AI client can also check `device_info.capabilities.browser`. File and shell permissions are separate; browser use does not require enabling shell or general file writes.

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

## Choose which sites may be opened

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
| `sandboxed_only` | Browser sessions are offered beside a shell only while shell commands run in the [sandbox](hardening.md#shell-sandbox). The sandbox hides the browser's storage and the policy file from them. |
| `deny` | Browser sessions are not offered while the device has a shell. |

When a shell conflicts with this policy, it remains available and the browser reports `shell_not_sandboxed` or `shell_enabled`. Devices without a shell are unaffected.

When the Agent starts with both enabled, it prints what that means. `device_info.capabilities.browser.shell` reports whether a shell is enabled, whether it is sandboxed, and the value in effect.

Know its limits. With `allow`, nothing stops a misled AI from running a command. `sandboxed_only` keeps commands away from the browser's storage and the policy; with `sandbox.network` set to `true`, a command can still reach your network.

## Start and verify a task

Ask your connected AI client to use the specific device and website, for example: “On my test device, open the development site, read the pending records, and report which pages you covered.” Identify the device first if its name is ambiguous.

`browser_do` executes page steps in order. `browser_read` reads a page, tabs, sessions or diagnostics. `browser_see` returns a screenshot. `browser_files` lists downloads and one-use upload approvals. See the [browser tool reference](browser-ai-interface-zhCN.md).

When restricting `allowed_operations`, enable `browser_read` alongside `browser_do`. Include `browser_human` for human takeover and file approvals.

Normal text fields, native single-select controls, checkboxes, links, buttons, page scrolling, tabs and supported frames are available. A date, a time, a colour and a slider are filled with a value in the form that field holds, such as `2026-03-04`, `09:30`, `#ff8800` or `7`. The AI cannot fill a password field: the step fails with `browser_sensitive_input` and the text is not sent to the page. Enter passwords and verification codes on the human page, not in AI tool arguments.

A step names its element, for example "`Approve` in the row of `Order C1`". When the description fits several elements, the reply lists the candidates and the step is not carried out. The reply to each step says which part of the page changed. After a failed step the following steps are not carried out. When the outcome of a step is unknown, the reply says so and the page may have received the input: check the page with `browser_read` before doing anything else, and do not simply repeat the step.

A read can cover part of a page: `find` returns the places that hold a text, and `filter` limits the read to controls. When a long page was not read to its end, the reply says how to read on; an incomplete read does not prove that a record is absent. A page can change while it is read, and the reader does not freeze a site that keeps changing into one moment.

For a canvas or closed shadow component, take a screenshot with `browser_see` and use `{"at":[x,y]}` once while the frame remains unchanged. If the target is uncertain, hand control to the user.

`browser_do` is a write and needs an operation receipt. Integrations can reserve and save an ID with `prepare_operation` before the call, so that the same operation can be queried if the response is lost. Core prepares one when the ID is omitted. After the browser acknowledges input, the result on the site still has to be checked.

## Sign in and return to the AI

Follow the takeover link in the tool reply or open the browser session from the device page. Sign in as the device owner. Opening the page does not take control.

Select **Take / reclaim control**. AI reads and actions pause. Click the remote page's text field before using the protected text input, then complete the supported login steps. The controls act only inside this browser viewport. Native OS dialogs, hardware security keys, biometric prompts and automatic CAPTCHA solving are not supported.

Before selecting **Return to AI**, inspect the pages and remove content that should remain private. Confirm that the page and related file metadata can be shared. Return to the original AI conversation and say “continue”; handing back control does not automatically wake a finished conversation. The AI should query the existing session and obtain fresh references.

If an input result is uncertain, the page stops further input. Use **Check browser status**, then explicitly reclaim control when permitted. Do not repeat uncertain input. **Close remote browser** closes the owned browser; it cannot undo requests the website already received.

## Keep a login or transfer a file

Sessions use temporary profiles by default. With `browser.persistent_profiles` enabled, supply `"profile":"work"` on an `open` step to create or reuse a named profile. Use `browser_read` with `"what":"profiles"` to list profiles and `{"delete_profile":"work"}` to remove an unused profile.

With `downloads` enabled, supported HTTP document attachments appear in `browser_files` and **Browser files**. Save them from the authenticated page. Each download must have an explicit length, status 200 and no content compression. Blob and streaming downloads without a length are unsupported. File bytes are not returned to the AI.

With `uploads` enabled and `file_authorization` version 1 available, use `files_url` or select **Approve a file** from the session list. Confirm the destination site and the local file for one selection. The AI keeps browser control, gets the `file_grant_id` from `browser_files` and gives the file to a file input of the current main document with the `upload` step of `browser_do`. The grant expires ten minutes after creation and stays consumed if selection is uncertain. Selecting a file can start an upload immediately. A later form submission is a separate action.

## Limits and cleanup

- At most two sessions and eight tabs per session. Sessions close after ten idle minutes; disconnected sessions pause and close after the Agent's five-minute offline grace.
- Temporary browser profiles are removed when their owned processes stop. Named profiles persist until explicitly deleted; at most sixteen are stored per device binding. Profile/cache disk usage and browser memory do not have a hard quota.
- File staging allows 32 MiB per file, 128 MiB in total and sixteen entries shared by uploads and downloads. Completed downloads expire after 24 hours. Consumed upload copies expire no later than 24 hours after creation. Closing a session does not remove completed downloads.
- Confirmed unbinding removes this binding's private browser profiles and artifacts after owned work stops. If cleanup cannot be confirmed, unbinding remains pending and retains the binding record for retry. Other bindings and local downloads are unaffected.
- Restarting the Agent discards unfinished downloads and staged uploads. Sessions and website actions are not replayed. If cleanup is pending, verify that the owned browser processes have exited before reusing a profile.
- `.rdh-browser` is private Agent storage, excluded from file reads, writes, listings, searches and configured roots. Matching ignores case; Windows also checks normalized directory paths to reject short-name aliases. Shell permission still grants the Agent OS user's authority; this exclusion is not a shell sandbox or a boundary against that same OS account.

See the [implementation guide](browser-implementation-zhCN.md) for source ownership. Validate image rendering, task continuation, performance and usability with the intended AI host, operating system and browser. First-use permission configuration and browser installation are currently local steps; the web page reports readiness and recovers existing sessions.
