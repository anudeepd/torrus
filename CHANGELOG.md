# Changelog

## [Unreleased]

### Fixed

- **A highlight strip stayed at the top of a terminal after the selected text scrolled out
  of view.** The highlight now disappears with its text and returns when scrolled back;
  the selection itself is kept, so copying after scrolling still works.

- **`vi` could hang after opening a file.** Terminal replies to cursor-position,
  device-attribute and color queries were discarded, so a full-screen editor
  waiting for one never redrew. Torrus now forwards those replies after the
  reconnect quiet period and keeps them out of broadcast input.

- **Modifier keys revealed residual focus rings outside the tab bar.** Shared input-modality
  tracking now covers the shell, sidebar controls, context menus, settings, SFTP controls and
  admin focus styling, replacing the tab/menu-only bookkeeping. Pointer-focused controls stay
  quiet on Shift, Ctrl, Alt and Meta; Tab, Shift+Tab, arrows and Alt+Arrow tab reordering retain
  visible keyboard focus. Native selects no longer keep pointer-only focus borders. Text-entry
  feedback, terminal caret focus and split-pane state indicators remain intact.

- **Release artifact validation was too permissive.** Releases now serialize through a
  non-cancelling workflow group and reject wheel/sdist files whose names or versions
  do not match the current Torrus package.

### Changed

- Drop the Torrus/Xwing upload-engine parity test. Torrus and Xwing now maintain
  their upload implementations independently.

- The release workflow now offers `patch`, `minor`, and `major`; it synchronizes release
  versions and commits the version bump to `main` before publishing.

## [0.2.58] - 2026-10-21

### Fixed

- **Uploads could fail with HTTP 413 even for a 1 MB file.** When a reverse proxy rejects an
  upload window, Torrus now halves the window and retries it, then replans the remaining file at
  that smaller size down to 64 KiB. Upload requests remain same-origin, so this also works when
  Torrus is hosted over plain HTTP.
- **Live SSH sessions could be cleaned up while still attached, and detached sessions could lose
  part of their four-hour recovery window.** Cleanup now retains sessions mapped to a live socket,
  starts the recovery window when the last socket disconnects, refreshes it on reattach, and uses
  monotonic time so wall-clock changes cannot expire sessions early. Detached sessions are still
  reaped after four hours.
- **A pointer-opened tab context menu showed a focus ring before keyboard use.** The ring now stays
  hidden until the user interacts with the menu by keyboard; keyboard-opened menus keep their ring.

### Changed

- Clarify in the README how to remove a writable Bash `TMOUT`, what to do when it is readonly, and
  why `bash && unset TMOUT` does not unset it in the child shell.
- Replace tag-triggered publishing with a manually dispatched release workflow. Each run checks
  the code, builds and smoke-tests distributions, and stores the wheel and source archive; GitHub
  Release and PyPI publishing happen only when explicitly enabled. See `RELEASING.md`.

## [0.2.57] - 2026-10-01

### Fixed

- **App chrome had no visible focus ring.** Buttons, links, inputs and selects across the admin
  console, the confirm modal, the tab bar, the session sidebar and the settings dialog fell back to
  Chromium's `outline: auto`, which is drawn in `rgb(16, 16, 16)` — all but invisible on these dark
  surfaces. They now ring with the app's 2px brand ring on `:focus-visible`, with `outline: none` so
  the two cannot stack. The admin tables' headers also carry `font-medium` instead of the browser's
  bold.
- **A tab that was clicked lit its focus ring the moment Shift was pressed.** Chromium focuses the
  pressed button and then treats any key press as keyboard interaction, so holding Shift — the
  standard gesture for scrolling horizontally — rang a tab the user had only clicked. The ring is
  suppressed while focus is pointer-originated (Shift, Ctrl, Alt and Meta do not clear it; every
  other key does), and keyboard focus still rings the tab.
- **The settings dialog opened with the focus on "Reset to defaults".** `Ctrl+;` put the focus ring
  on the header action, so a stray Enter wiped the settings; the first setting (scrollback lines)
  now takes the focus instead.
- **The sessions rail snapped instead of easing.** Collapsing or expanding it swapped the width in a
  single frame, which read as a glitch next to the panel that slides and fades inside it. The rail
  now tweens its width between the 32px strip and the panel, and skips the tween while the resize
  handle is dragged so the edge tracks the pointer; the handle moved into the wrapper, because the
  rail clips its children while the width moves.

## [0.2.56] - 2026-10-01

### Fixed

- **Scrollbars were unstyled in Firefox and Waterfox, and the terminal's differed in Chromium.**
  The app-wide bar was asked for only with `::-webkit-scrollbar`; Firefox and Waterfox ignore
  those rules, so every scroll region (sidebar tree, query log, column picker, admin tables,
  dialogs) fell back to the platform bar — measured in Waterfox 6.7.4 (rv:153.0) beside the
  terminal's, whose `.xterm-viewport` did set the standard properties: **14px white next to
  8px dark**. Waterfox also cannot be told apart from Chromium in CSS, because it answers
  `CSS.supports('selector(::-webkit-scrollbar)')` with true while rendering nothing from the
  rules, so an `@supports` guard is not an option; and Chromium cannot simply be given the
  standard properties, since Blink prefers them over the custom rules (that is why the
  terminal rendered 12px native next to the app's 8px custom bars). `utils/scrollbarFallback.ts`
  now probes before the first paint — a throwaway scroll container styled with
  `::-webkit-scrollbar { width: 4px }` — and marks the document
  `html[data-scrollbars='standard']` only when its gutter does not become 4px. That attribute
  carries the fallback in `index.css`, and the `.xterm-viewport` rule no longer sets the
  standard properties unconditionally, so Chromium gets its custom 8px terminal bar back while
  Firefox and Waterfox get thin dark bars everywhere.

- **Lists that reserve row heights were taller than their contents, so rows moved under
  the pointer.** `content-visibility: auto` needs `contain-intrinsic-size` to describe the
  *content box* of a row it has not rendered yet, padding excluded — every use here passed
  the whole row height instead. The SFTP listing reserved 36px for a 24px content box, so
  200 files were laid out 44px tall until each row had been scrolled past and settled at its
  real 32px: the list opened at **8124px** for a **6432px** listing, the scrollbar thumb read
  8.8% instead of 11.1%, and the height collapsed in steps (8124 → 7884 → … → 6432) as rows
  rendered. Scrolling to the middle of the track landed on `file_122` of 200 instead of
  `file_100`, and a click during that collapse selected the wrong row. The intrinsic size is
  now the row's content box, per breakpoint (`1.5rem` desktop, `2.25rem` under `xs` where
  rows grow to `min-h-11`); the sidebar list, 2px too tall per unrendered row, now says
  `2.125rem` for its 34px content box. Both lists report a constant scrollHeight now, and the
  thumb matches the content. The admin tables' rows also carried the pair, where the
  properties do nothing at all: containment does not apply to internal table boxes, so a
  `<tr>` keeps its natural height and the reserved size is never used (measured: 100 rows at
  `auto 2.25rem` laid out at their real 26px). Those four are gone; the activity table's
  budget has to come from paging, not from this.

- **A double-click that followed a tab switch opened the rename field with the name
  selected.** The rename gesture is a double-click on a tab, but a quick switch produces one
  too: the first press activates the tab and the second arrives as `dblclick`, so switching
  tabs by clicking twice dropped the tab into rename mode with its whole name highlighted —
  the "tab name highlights at random" report. The bar now remembers which tab the current
  click sequence activated and reads a double-click that follows that activation as a switch.
  A deliberate double-click on the tab that was already active still opens the field with the
  name selected.

- **App chrome text could be selected.** A drag that started in a gap and crossed the
  workspace painted the empty-state sentence blue, and control captions elsewhere behaved the
  same way, because only a few containers opted out. Controls (`button`, `label`, `th`,
  `summary`, tabs, options, menu items) are now `user-select: none` in the base layer, the tab
  bar and the empty state opt out as regions, and text fields are re-enabled explicitly since
  `user-select` is inherited. Terminal output, file listings, dialog text and table data stay
  selectable.

- **A pasted line containing emoji or symbols was drawn garbled.** xterm.js sized
  cells with its Unicode 6 tables, where emoji and symbols such as ✅ ❌ ⚡ ⭐ 🚀 take
  one cell, while the remote side (readline, zsh, tmux, through libc's `wcwidth`)
  gives them two. Every cursor move the remote made then landed in the wrong cell:
  glyphs overlapped, the cursor drifted away from the text (four rows below it under
  tmux) and the next edit redrew the line on top of itself, although the shell's buffer
  was intact and the command still ran. The longer the pasted line, the more of these
  characters it holds, so a big paste is where it showed. The terminal now uses the
  Unicode 11 tables (`@xterm/addon-unicode11`). Emoji added after Unicode 11 (2018)
  still measure one cell.

- **A socket that dropped mid-session garbled the terminal on reconnect.** Every
  tab re-registered when the socket came back, and the server answered by replaying
  its last 10 KB of output into a terminal that already held it, drawing that slice a
  second time on top of whatever was there. Under a big paste, where megabytes of echo
  are in flight, the browser is also far behind by then, and the replay landed mid-line.
  Output is now numbered by its position in the session's stream: the browser reports
  where it got to and the server sends only the bytes it missed. When more was missed
  than the server keeps, the browser clears and rebuilds the screen from the buffer,
  as a page reload does, and the session is asked to repaint. Rebuilding the screen
  collapses the scroll area, which xterm.js read as the reader scrolling to the top and
  then stopped following output for good; the terminal now stays at the bottom until a
  scroll says otherwise. `Client disconnected` also logs the reason the socket closed
  (`ping timeout`, `transport close`, …), which is what tells this apart from a closed tab.

## [0.2.55] - 2026-09-29

### Fixed

- **Two eye icons in Firefox's password fields.** Firefox can draw its own reveal
  button inside `<input type="password">` (`layout.forms.reveal-password-button.enabled`:
  on in Nightly, some forks and any profile that sets it), next to the app's own
  toggle. Page CSS cannot hide it: `::-moz-reveal` is user-agent-only, `::-ms-reveal`
  is Edge's, and painting it invisible is undone by Firefox's
  `input:autofill { color: FieldText !important }`. The login page and `Input` now
  measure whether the browser reserves room for its own button and, if it does, show
  only that one and drop the room they kept for the custom toggle.
- The login page is now the same page as lagun's, xwing's and ldapgate's apart from branding:
  guarded `sessionStorage` access (blocked storage can no longer throw after a failed
  sign-in), the error takes focus and the username is autofocused only when there is no error,
  focus-visible outlines, `spellcheck="false"` on the username field, an `aria-hidden` brand
  mark, a visible `<h1>` instead of a hidden one, `100svh` instead of `100dvh`, and the
  "Signing in…" label. Fields key their focus ring on `:focus` rather than `:focus-visible`,
  so the ring is visible for the pointer too.

## [0.2.54] - 2026-09-29

### Fixed

- **Uploads over 10 MB failed behind LDAP auth.** ldapgate rejects any request
  whose body exceeds `proxy.max_body_size` (default 10 MB) with a bare 413, but
  the upload window defaults to 32 MB. The window is now capped at
  `max_body_size` when an ldapgate config is loaded.
- **A failed finalize showed "Upload session not found".** The server drops the
  session when the remote write fails, so the client's retry of `/complete`
  returned 404 and hid the real reason (for example "Permission denied"). A 500
  from `/complete` is no longer retried, so the server's message is shown.
- **An upload could hang for good after a network drop.** When a window failed
  twice the client halved it and left the abandoned tail for the next pass, so
  the other workers raced ahead of the gap. The SFTP sink writes in order and
  buffers out-of-order windows, and once that buffer filled every worker blocked
  waiting for a gap nobody was going to send. The abandoned tail is now queued
  next, ahead of later windows. The sink also no longer parks a write behind a
  full buffer indefinitely: after 60 s it answers with a retryable 503, so no
  client can be held open by a gap that never fills.
- **Enter in the New folder dialog created the folder and reopened the dialog.**
  Closing the dialog returned focus to the New folder button while the Enter
  keypress was still being handled, which activated it again.
- **Ctrl+L in the SFTP browser** now edits the path on every platform, as the
  terminal already claimed it from the address bar.
- **Abandoned upload staging files stayed on the remote host forever.** An upload
  the server no longer tracks (restart, lost SSH connection, killed process)
  leaves its hidden `.name.upload-part-<id>` file behind. Listing a directory now
  removes staging files untouched for twice the session TTL (six hours at
  minimum), so a live or paused upload is never touched.

### Changed

- **A failed request names the failure, not the code path that raised it.** The
  envelope's `code` was the status-derived string and its `message` was whatever
  `HTTPException.detail` held, which on the upload router is a bare snake_case
  identifier — users saw `invalid_size` or `session_owner_mismatch` where a
  sentence belonged, and clients had to parse prose to tell them apart. Those
  identifiers are the `code` now and each carries its own copy, free-text details
  keep the status-derived code, the static and SPA fallbacks answer with the same
  `{ok, code, message}` envelope (`not_found`) instead of a bare `{"detail": …}`,
  and an unbuilt frontend answers `frontend_unbuilt` with "The app is temporarily
  unavailable. Try again shortly." instead of a build command. The websocket
  errors (`ssh:error` on a missing session or a mismatched owner) carry the same
  copy as their HTTP counterparts.
- **A contrast and focus pass over the app shell.** Placeholders move from
  `slate-700` to `slate-400` and `text-2xs` labels become `text-xs`; the admin
  console's `amber-300`/`green-300` status text becomes `-400`; every control
  whose outline had been removed carries a `focus-visible` ring (dialog and picker
  buttons, context-menu items, the pane close, the sidebar rail toggle); disabled
  toolbar buttons use `disabled:opacity-50`/`cursor-not-allowed` instead of
  hand-written class branches; dialog titles are sentence case and the command
  palette names entries the way the toolbar does ("New tab", "Split", "Exit
  split"); the admin view tabs read one `VIEW_LABELS` map instead of printing
  their raw keys; the two copies of the lazy-pane fallback are one `PaneFallback`
  component; and the favicon is redrawn on a 128 viewBox.

## [0.2.53] - 2026-09-27

### Fixed

- **A dialog could span the whole viewport.** The panel's base class list sets
  `w-full` and every consumer sets its own width (`w-80`, `w-72`, `w-[520px]`),
  but class lists went through `clsx`, which only concatenates — so the base class
  won on stylesheet order and six dialogs rendered edge to edge (the close-tab
  confirm measured 1248 px inside a 1280 px viewport, and 358 px on a 390 px
  phone). Class logic now goes through `cn` (clsx + tailwind-merge, with the
  project's z-index scale registered so the layer tokens merge too), which is what
  makes a consumer's class beat the default it collides with. The `!p-0` / `!p-6`
  markers that worked around the same trap are gone.
- **Deleting a saved session asked for nothing.** The row's context menu, the
  compact menu and the toolbar button removed the entry from storage on one
  click; all three now open a `role="alertdialog"` confirmation first.
- **Icon-only controls had no accessible name.** The tab close button, New tab,
  Settings, Admin, Logout, Exit split, Split, Broadcast, Close All, the SFTP
  toolbar, the session row actions, the pane close and both pickers' close
  buttons were labelled by `title` alone (or not at all), and the toolbar's text
  labels disappear below the `wide` breakpoint. Each carries an `aria-label` now,
  and every decorative lucide icon is `aria-hidden`.
- **The saved-session row was a `div` with a click handler.** It is a button
  again, so Enter/Space select it, and Shift+F10 opens its action menu.
- **Form fields were unnamed and unlabelled.** Session edit, save-session, the
  connect form, the admin filters and the SFTP dialogs now associate their labels
  (`htmlFor`/`id`), set `name` and `autocomplete` (credentials keep
  `username`/`current-password`), use `inputMode="numeric"` for ports, announce
  validation with `role="alert"`, and Connect focuses the first invalid field
  instead of only printing a line below the form.
- **Keyboard gaps.** The SFTP breadcrumb bar was a clickable `div` (now a
  keyboard-operable control), the inline rename fields showed no focus ring, and
  the skip link's landing point (`<main>`) had its outline removed with nothing
  in its place.

### Changed

- **Motion stays on the compositor.** The sidebar rail swaps its width instantly
  and the panel inside it slides and fades instead of tweening `width`; the admin
  session details, the broadcast picker's disable row and the layout picker's slot
  rows fade and translate rather than animating `height`; the admin table viewport
  swaps its cap without a `max-height` transition (and caps at `70dvh`, not `70vh`);
  breadcrumb segments fade under a static cap instead of tweening `max-width`; and
  tap feedback uses the 180 ms `microTransition` token rather than the 280/380 ms
  surface tokens.
- **Long lists, scroll containers and fixed layers.** `content-visibility: auto`
  on the session rows, the admin tables and the SFTP listing; `overscroll-contain`
  on the scrollers so they cannot chain to the page behind; safe-area padding on
  the fixed dialog and drawer layers; `min-h-dvh` on the admin 401 screen.
- **Copy and numbers.** `…` in placeholders and status text, `text-balance` on
  headings and `text-pretty` on body copy, `tabular-nums` on the admin stat tiles
  and the activity timestamps (now formatted with `Intl.DateTimeFormat`), byte
  sizes through `Intl.NumberFormat`, and the ten `tracking-*` overrides dropped.
- **139 square `h-N w-N` pairs became `size-N`**, and the two empty states (the
  shell's and the SFTP listing's) gained a next action instead of a sentence.

## [0.2.52] - 2026-09-27

### Fixed

- **The server-side redaction backstop never ran.** `_record_ssh_output_audit`
  only fed the prompt detector keys that were already in `_output_tails`, and
  the only writer of that map was the detector itself, so it stayed empty and
  `_sensitive_prompt_pending` was never populated from output. Input answering a
  password/sudo/mysql prompt from a client that does not send `sensitive: true`
  was buffered as an ordinary command and stored in the clear. Prompt state is
  now keyed by `(session_id, tab_id)` — the SSH session, which outlives a socket
  reconnect and is all the output callback knows — and the detector is fed
  directly. `_sensitive_prompt_pending` and `_forget_output_tail` follow.
- **A blank page when a code-split chunk fails to load.** The lazy
  `AdminConsole`, `TerminalPane` and `SFTPBrowser` chunks were rendered inside
  `Suspense` with no error boundary, so a rejected dynamic import (stale shell,
  refused fetch) unmounted the whole React root. `PaneErrorBoundary` (extracted
  from the split pane's) now wraps all three, with a reload affordance.
- **The command palette and the two pickers rendered with a 20 px inset.**
  `Dialog`'s default `p-5` beat the consumers' `p-0` on stylesheet order,
  because classes are concatenated rather than merged. The three full-bleed
  panels now override it explicitly (`!p-0`, documented on `Dialog`), and the
  session dialog's `p-6` is marked the same way.
- **Clicking a tab did not leave a broadcast-owned split.** `TabBar` was wired
  to the raw `setActiveTab` store action, so only the command palette ran
  `AppLayout.handleSetActiveTab`, which tears the split down. Activation now
  goes through the shell again, as its own `TabBarActions.setActiveTab`.
- **The tab rename field lost its arrow keys.** The tab strip's keydown handler
  claimed ArrowLeft/ArrowRight without checking the event target, so an arrow
  press inside the inline rename field moved the caret nowhere, activated the
  neighbouring tab, and blurred the field — discarding the edit.
- **Escape in a tab's context menu left focus on `<body>`.** The dismiss layer
  consumes Escape on window capture and stops propagation, so the menu's own
  handler (which restored focus) never ran; the restore moved into the dismiss
  callback. The rename field also prefilled from a `tabs` list frozen at first
  render, dropping the `(N)` disambiguator.
- **An upload stalled forever if a window was abandoned.** The streaming sink
  blocked a window that arrived ahead of its turn, but the engine stops reading
  a request body while its write blocks and only re-plans an abandoned window
  after every request in flight has settled — so a client that halves a window
  after two retryable failures (a DLP stall, a proxy 502, a dropped response)
  could never fill the gap it left. Out-of-order windows are now held in a
  bounded buffer and streamed as the head reaches them, and `finalize` refuses
  to publish bytes still held behind a hole rather than renaming a short file.
- **A failed publish destroyed the file it was replacing.** The posix-rename
  fallback removed the destination before it knew the rename would succeed, so a
  connection drop or a read-only directory between the two requests lost the
  user's file. The destination is now moved aside (to a hidden, per-session
  name) and restored if the staging file cannot take its place, and a directory
  at the destination is refused rather than displaced.
- **A closed SSH send window killed the tab.** `Channel.settimeout` bounds sends
  as well as reads, so with the shorter read poll a remote that stopped reading
  for a second — a slow disk behind `cat`, a program that had not read its input
  yet — raised `socket.timeout` out of the write path, which the session handler
  treated as a dead connection and tore the tab down. The send loop now waits
  for the window to reopen, the way a terminal does.
- **`sftp:delete` refused more than 500 paths by raising.** The cap branch passed
  a code and message where `_emit_sftp_error` expects an `SFTPError` and an
  operation, so the handler raised `AttributeError` and the client received
  neither a result nor an error.
- **A clone refused at the session ceiling hung on "Connecting…".** The refusal
  was emitted under `new_tab_id`, which no client handler routes on, instead of
  `tab_id`.
- **`Referrer-Policy: no-referrer` broke LDAP logout.** ldapgate's logout
  handler rejects a POST whose `Referer` is absent, and the SPA submits logout as
  a same-origin form POST that inherits the document policy. The header is now
  `same-origin` (cross-site referrers are still suppressed), which is also
  stricter than ldapgate's own `strict-origin-when-cross-origin` where it
  applies.
- **One unparseable `known_hosts` line refused every connection, silently.**
  Both `HostKeys` loads caught only `OSError`, but paramiko raises
  `InvalidHostKey` for an OpenSSH marker (`@cert-authority`, `@revoked`) or a
  malformed key field and `UnicodeDecodeError` for a non-UTF-8 line — neither is
  an `OSError`, so the exception escaped `SSHManager.connect` before any error
  handler and the tab waited on "Connecting…" forever. An unreadable store is
  now a warning and the connect continues.
- **A zero-byte upload whose sink could not be opened returned a bare 500.** The
  new publish path calls `open_sink`, which torrus maps to `UploadSinkError`
  while the engine only catches `HTTPException` there, so the error escaped the
  route and left the session registered and marked `closing`. The adapter now
  raises `HTTPException`, which is also what keeps the first window's open
  failure inside the error envelope.
- **A tab's lock could be forgotten while a request still held it.** `close_sftp`
  popped the tab's lock after releasing it, so a coroutine already queued on that
  lock and a later one that created a fresh lock could drive the same paramiko
  SFTP client at once. The lock entry now carries its user count and is dropped
  only when the last user is done.
- **A press rule silently cancelled every button's hover fade.** `.motion-press`
  declares its transition with the `transition` shorthand, which outranks the
  `transition-colors` utility on the same element, so narrowing it to `transform`
  in 0.2.51 left `Button` with no colour transition at all — hover changes snapped
  while every sibling control still faded. The rule carries `transform`, `color`
  and `background-color` again and owns them outright, and
  `frontend/test/motion-imports.test.ts` (restored: it was deleted in 0.2.51) now
  fails if the rule stops covering the properties the buttons change.

- **A keystroke could queue behind another tab's idle read for 30 s.** The
  channel read timeout was raised from 0.1 s to 30 s while the SSH pool stayed
  sized by CPU count, so on a small host more sessions could be parked in a read
  than the pool has workers. The hold is 1 s and the pool now covers the session
  ceiling the README documents.
- **Re-registering a layout duplicated terminal scrollback.** Applying a layout
  or a broadcast re-emitted `session:register` for every tab it contains, and the
  server replayed that session's whole output buffer into an `xterm` that already
  held it; the shell now registers only the tabs that are not attached yet.
- **Closing the active pane could strand the shell outside its split.** The shell
  fell back to a single view of a tab that was no longer in the focused layout;
  the focused layout's tab is re-activated instead.
- **Logging out raised the browser's "leave site?" prompt.** `AppLayout` cleared
  its beforeunload guard on redirect events but not on logout, so the native
  prompt — and cancelling it — left the user under the non-dismissable "Signing
  out" overlay. It now listens for `AUTH_LOGOUT_EVENT` too.
- **A window (`PUT`) or `complete` that arrived after a session began closing
  wrote into a sink whose file was already being published.** Both paths now
  answer 409 `Upload session is closing` once the session is marked closing.

### Motion

- **Motion the audit pass had left out.** Surfaces that appeared or disappeared
  with no transition now use the app's tokens (`fade`/`surface` +
  `exitTransition`/`surfaceTransition`, `@keyframes torrus-tab-content-in`):
  the admin console's notice and error banners, the session sidebar's import
  banners, the field-error lines in `Input`, the session editor and the save
  dialog, the find bar's "No match" badge, the admin session-details panel and
  the expanded activity input, the file-list skeleton and empty state, the SFTP
  selection toolbar, and saved-session and file rows (exit-only for the file
  listing, so a large directory pays for no enter animation), plus the admin
  console's table viewport, whose height now eases with `transition-[max-height]`
  when a row is expanded.
- **A layout swap could leave the panes blank.** Wrapping the main area's three
  branches in one `AnimatePresence` kept the outgoing branch mounted while the
  incoming one already ran: terminal panes adopt their cached xterm node on
  mount, so the outgoing pane's cleanup detached the node the live pane had just
  taken over, and every terminal in the app rendered empty (measured: 9 attached
  terminals before entering split, 0 after, and only 7 recovered on exit). The
  swap is sequenced (`mode="wait"`, so the outgoing branch is gone before the
  incoming one mounts) and the cache detach now checks ownership before it
  removes anything.
- **The compact sessions drawer animated in but not out.** It returned `null`
  whenever it was closed, including while a parent `AnimatePresence` was playing
  its exit, so the declared slide-out never ran; it stays rendered during the
  exit now (`useIsPresent()`) and closes with the same slide and scrim fade it
  opens with.
- **Controls that snapped while their siblings faded.** `SFTPBrowser` had no
  `transition-colors` anywhere (breadcrumbs, path buttons, column headers, rows,
  menus) and the same omission covered the admin console's inputs and link, the
  split-layout select, the focused-pane outline, the transfer queue's row
  buttons, the terminal find bar's three buttons and the three error-fallback
  buttons; the active-tab underline's `exit`
  never ran, and the tab strip's empty state and single/split shells swapped
  instantly.


## [0.2.51] - 2026-09-22

### Security
- Private-host guard: `TORRUS_ALLOW_PRIVATE_HOSTS` now also covers RFC 6598 shared address space (`100.64.0.0/10`), which overlay networks such as Tailscale use.
- **SSH host keys are now verified.** Connections load the system
  `~/.ssh/known_hosts` plus a Torrus-managed store and refuse a host whose key
  has changed, printing both fingerprints. An unknown host is recorded on first
  use (`TORRUS_SSH_HOST_KEY_POLICY=accept-new`, the default) or refused outright
  with `strict`. Previously every key was accepted and nothing was remembered.
- **Private, loopback, link-local and cloud-metadata targets are refused by
  default**, by name as well as by literal address, in both LDAP and non-LDAP
  deployments. Set `TORRUS_ALLOW_PRIVATE_HOSTS=true` to allow them; the older
  `TORRUS_ALLOW_PRIVATE_HOSTS_WITHOUT_LDAP` is honoured as a deprecated alias.
- **The server decides what counts as sensitive input.** Prompt detection now
  reads the output stream server-side and can only be *added to* by the client
  hint, so a modified client can no longer keep a secret out of the redaction
  path.
- **Bulk archives are spooled to disk and capped.** Each member is streamed in
  bounded reads instead of the whole file being materialised, member names are
  normalised so a hostile filename cannot escape the extraction directory, and a
  selection larger than `TORRUS_BULK_ZIP_MAX_BYTES` (2 GiB) is refused before
  the archive starts.
- `sftp:delete` accepts at most 500 paths per request, matching `sftp:mkdirs`.
- The response CSP gained `frame-ancestors 'none'`, `form-action 'self'`,
  `base-uri 'self'` and `object-src 'none'`, and `connect-src` is `'self'`
  instead of any host on `ws:`/`wss:`. Without ldapgate, responses now also
  carry `X-Frame-Options`, `X-Content-Type-Options` and `Referrer-Policy`.

### Added

- Continuous integration: `test.yml` runs ruff and pytest on 3.10-3.12 with the
  `ldap` extra, the frontend suite, a production build whose bundle must match
  what is committed, a wheel smoke test and a tag-versus-version check;
  `release.yml` gates a tag, rebuilds, diffs the bundle and publishes through
  PyPI OIDC.
- `make lint`, `make test`, `make check` and `make verify-assets`, plus the
  `[tool.ruff]` configuration the declared `ruff` dependency never had. The
  first run found 51 issues; they were fixed rather than suppressed.
- A web app manifest and an Apple touch icon, so the terminal installs to a
  home screen. Both are served with their real content types and added to the
  ldapgate static allowlist.
- Code splitting: the terminal, the SFTP browser and the admin console load on
  demand instead of with the shell.
- One `Dialog` primitive now backs all nine dialogs - overlay, scrim, focus
  trap, Escape through a shared dismiss stack, transitions - replacing eight
  hand-rolled shells.
- Keyboard access where only the mouse worked: `F6` moves focus out of the
  terminal to the active tab, `Alt+Left`/`Alt+Right` and two context-menu items
  reorder tabs, the split divider resizes with the arrow keys, and the admin
  console's compact view switcher is a real tablist.
- Behavioural tests for the settings dialog, the command palette and the layout
  picker, an audit-CLI suite covering the escaping contract, and one
  token-parity file replacing three that asserted source text.

### Changed

- Every HTTP error uses one envelope, `{"ok": false, "code", "message"}`
  (previously the upload routes answered `{"detail": ...}`).
- Responses are gzipped above 1 kB: the shell was shipping about 1.2 MB
  uncompressed.
- The Socket.IO client starts on long polling and upgrades to WebSocket when the
  proxy allows it, instead of pinning polling.
- An idle SSH session no longer re-submits to the I/O pool every 100 ms, and a
  new `TORRUS_MAX_SSH_SESSIONS` ceiling (default 128) refuses new sessions
  rather than letting every terminal stall when the pool runs dry.
- An interrupted download no longer holds a tab lock across chunks: each SFTP
  request takes it, so a concurrent listing cannot interleave with a read.

### Fixed

- Contrast, measured on the SFTP surface: the faint tier failed 16 of 29 text
  nodes, the connect button measured 3.82:1 at rest and 2.54:1 on hover, and
  placeholders 2.66:1. All three now pass (0 of 33, 4.82:1 and 4.77:1, 6.96:1).
- Twelve primary controls were under 24x24; only the off-screen skip link
  remains below it, by design.
- Landmarks and headings: `main`, `nav`, an `h1` and a skip link; the tab strip
  is a real tablist with `aria-controls`, roving `tabindex` and a `tabpanel`,
  and the context menus have menu semantics instead of button roles.
- A refused connection now announces itself: `role="alert"` with `aria-invalid`
  and `aria-describedby` on every field, in the connect form and on the login
  card, which also gained a heading, a `main` landmark, `theme-color` and
  `viewport-fit=cover`.
- Duplicate tabs are numbered - `root@host (1)`, `(2)` - instead of carrying
  three identical labels.
- Bulk download held a whole archive member between drains and peaked at
  1,268.8 MB of RSS for a 400 MB archive. Draining per block, with the spool
  reporting itself non-seekable so `zipfile` writes data descriptors instead of
  seeking back to patch member headers, brings the peak to 84.7 MB, flat from
  64 MB of payload onward.
- The known-hosts store was parsed once per process, so removing a stale entry -
  the remedy the mismatch message itself prescribes - had no effect until a
  restart. It is re-read on every connect.
- The connect throttle keyed on the client address alone, which behind a
  reverse proxy with no `trusted_proxies` entry gives every user one shared
  bucket of ten attempts a minute. It is now ten per socket plus sixty per
  address.
- The split divider was drag-only: it is now a focusable `separator` with a
  label, orientation, values and arrow-key resize.
- The admin console's compact view switcher claimed `role="tab"` with no
  tabpanel, no `aria-controls` and no arrow keys, and its controls had no focus
  ring.
- Maps that grew for the life of the process now prune: issued CSRF tokens, SSH
  generation counters, per-tab SFTP locks and policy-store backups.
- Locks are no longer held across a yield in either download stream, upload
  eviction aborts its victims after releasing the store lock, and `clone`
  closes the replaced session outside the manager lock.
- `test_upload_engine_parity.py` could not detect the drift it guarded; it now
  compares the vendored copies byte for byte. The sdist ships
  `tests/conftest.py`.


## [0.2.50] - 2026-09-20

### Changed

- Share one login card with ldapgate, lagun and xwing: the same two animations (`login-card-in` 340ms, `login-error-up` 180ms), an always-present error slot whose message carries `role="alert"` with both fields linked to it by `aria-describedby`, one `:root` block instead of colours scattered through the stylesheet, and the same username rule (restore the saved name only after a failed attempt). The card now differs from the other three only by colours, name, brand mark, title and favicon.
- Take the darker green `#047857` for the submit fill and lighten to `#168163` on hover, so the white label keeps 4.82:1 while the hover still brightens the way the rest of the app does. The previous pair measured 3.77:1 at rest and 2.54:1 on hover against a white label; the app's own `brand-500` (`#10b981`) cannot carry white text at all.
- Move placeholders and secondary copy to `#86909d`: the old `#475569` measured 1.93:1 on the input surface and 2.66:1 on the page.
- Require ldapgate 0.1.28 in the `ldap` extra.

## [0.2.49] - 2026-09-19

### Added

- Re-read the open SFTP folder every 15 seconds, so a file another session creates, deletes or renames shows up on its own. The listing is replaced without a loading state or a cleared selection, and the refresh stands down while a dialog or menu is open, a transfer is queued or running, the pane is off screen, or the window is hidden; returning to the tab or the window refreshes straight away.

### Fixed

- Reloading the page dropped an SFTP tab back to the home directory, because the folder only lived in memory. A tab now remembers the folder it was showing and reopens there, falling back to the home directory when that folder is gone.
- Closing a dialog cut out in a single frame in two places: the "Close tab?" / "Close all tabs?" confirmation was never wrapped in `AnimatePresence`, and the Save Session dialog had no motion at all, while every other dialog faded. The SFTP folder listing and its "Loading folder…" strip were unmounted the same way, so neither played the transition their props described.

## [0.2.48] - 2026-09-16

### Changed

- Send upload bytes down an SSH exec channel (`cat`) instead of as SFTP write requests. SFTP caps a write at 32 KiB and answers each one, which measured ~117 MB/s through the upload sink and ~174 MB/s for the raw protocol on a local link; the same bytes measured ~254 MB/s through the channel on that link. The staging file, the range accounting and the atomic rename are unchanged.
- Upload 32 MB windows instead of 8 MB ones, and run four of them per file instead of one. Every window is a request, so an upload used to wait for the remote write plus a full round trip before it could send the next bytes; several windows in flight keep the remote host busy while the request socket is still filling. Tunable with `TORRUS_UPLOAD_CHUNK_BYTES` and `TORRUS_UPLOAD_CONCURRENCY`.

### Fixed

- Uploading a zero-byte file was refused with "Upload session has no data". The chunked engine now opens the destination itself when a file has no bytes, so the empty file lands like any other upload.
- Overwriting a file that already exists on the remote host failed at the final rename with "Failure". The staging file is now renamed over the destination when the server supports the posix-rename extension, and the old name is cleared first when it does not.
- An upload the remote host refuses partway through (a destination it cannot write, a full disk) reported "SSH connection lost. Reconnect to continue." instead of what the host actually said. Uploads now surface the remote writer's own message.

## [0.2.47] - 2026-09-15

### Changed

- Route SFTP uploads through the chunked upload engine shared with x-wing: the server tracks committed byte ranges, so a stalled or interrupted upload resumes from the bytes it already holds instead of re-sending a whole chunk.
- Keep one SFTP channel and one remote staging file per upload session, coalesce writes before they reach the transport, and publish with a single rename so the destination never shows a partial file.
- Drop the per-chunk 30-second client timeout that killed slow or DLP-inspected uploads; a request is abandoned only after a period with no byte movement.
- Chunk size no longer grows with file size: large files transfer in fixed 8 MB windows that the server may tune.
- Remove the Socket.IO inline upload path (`sftp:upload`), superseded by the chunked engine for every file size.

### Added

- Upload a whole folder by dragging it onto the file browser: the drop is walked locally, the destination folders are created on the remote host in one request (`sftp:mkdirs`), and each file uploads into its own folder. Re-uploading into an existing folder is a no-op for the folders that are already there.

### Fixed

- Show "waiting for server" while the server writes to the remote host instead of an apparently frozen upload.
- Explain an unreadable drag-drop instead of silently creating a zero-byte file named after the dropped folder.
- Keep the zip progress overlay on screen while an archive is building: a second "Download N as zip" request is ignored instead of clearing the overlay when the first request finishes.

## [0.2.45] - 2026-09-01

### Added

- Group consecutive command lines from the same session into collapsible blocks in the Admin Console's Submitted input view; stored audit rows remain one row per line.
- Add Type, Host, and Until filters to the Submitted input panel and activity API, with server-side kind routing across terminal and SFTP event tables and a live result count.
- Broaden activity free-text search to every audited column (command text, path, detail, user, host, SSH user, session, tab) while sensitive rows stay redacted.
- Add drag-to-reorder tabs (lagun parity), persisted with tab state and safe in split mode.
- Replace the scrollable-table chrome with a quiet icon toggle across all admin tables.

### Changed

- Rebuild bundled frontend assets for the release.

## [0.2.43] - 2026-08-24

### Fixed

- Show the command-palette toolbar button only in the compact (mobile) layout so desktop no longer displays the duplicate icon.
- Add regression coverage for the command palette button's compact-only visibility.
- Rebuild bundled frontend assets for the release.

## [0.2.36] - 2026-08-13

### Fixed

- Claim Ctrl+L for terminal clear and SFTP path editing only on macOS so Windows and Linux keep the browser's address-bar shortcut.
- Remove browser-reserved Ctrl/⌘+T, Ctrl/⌘+W, Ctrl+Tab, and Ctrl/⌘+K shortcuts from Torrus, and add a visible command-palette button in the toolbar.
- Add regression coverage for platform-safe shortcut handling across macOS, Windows, and Linux user agents.
- Rebuild bundled frontend assets for the release.

## [0.2.32] - 2026-08-02

### Fixed

- Auto-dismiss Admin Console success notices after five seconds.
- Make Enter submit Submitted input filters reliably from keyboard.
- Replace semicolon-separated admin and SFTP feedback with sentence-based copy.
- Rebuild bundled frontend assets for the release.

## [0.2.31] - 2026-08-02

### Added

- Support partial, case-insensitive username and command search in the Admin Console's Submitted input view, including Enter-key submission.

### Fixed

- Apply LDAP user disable and re-enable changes immediately without a Torrus restart.
- Animate terminal-to-admin navigation without skipped-transition errors or page flashes.


## [0.2.30] - 2026-08-02

### Added

- Apply permission and ownership changes to multiple selected SFTP entries from the file context menu.
- Add admin-console user allowlist entries without requiring a Torrus restart.

### Fixed

- Report non-empty remote directories with an actionable SFTP deletion error instead of the server's opaque `Failure` response.
- Keep current SFTP errors visible ahead of stale success notices.
- Label folder creation, rename, upload, download, listing, permission, ownership, and account-loading failures with operation context while preserving server details.
- Close disconnected SSH tabs without showing the active-session confirmation.
- Refresh the current SFTP directory after successful uploads, retried uploads, permission changes, and ownership changes.
- Remove cross-document view transitions from terminal/admin navigation, eliminating skipped-transition errors and page flashes.
- Restore SSH connection state transitions so retries clear stale authentication errors and successful connections leave the form.
- Animate terminal workspace entry when returning from the admin console.
- Preserve browser text selection while confirmation modals remain open.
- Improve retention cleanup copy and make irreversible deletion scope explicit.

### Changed

- Align SFTP dialog typography, field spacing, sentence case, path readability, and compact-viewport feedback controls with the rest of the app.
- Animate SFTP feedback rails, drag-and-drop overlays, action menus, disconnect states, and dialogs with the shared reduced-motion-aware motion system.
- Keep rename editor keystrokes isolated from file-browser shortcuts while preserving menu and dialog focus, arrow-key, and Escape behavior.
- Stream large SFTP downloads directly to the browser with 4 MB server chunks and a declared content length, avoiding full-file browser buffering.

## [0.2.10] - 2026-07-19

### Added

- Add a shared, reduced-motion-aware animation system for workspace surfaces, tabs, dialogs, saved sessions, connection states, SFTP navigation, and transfers.
- Preserve terminal ownership while adding continuity cues around normal and split layouts.
- Add a compact command palette for searchable tab switching and workspace actions, available from the header or with Ctrl/Cmd+K.
- Add a Lagun-style compact sessions drawer with an animated overlay, scrim, Escape dismissal, and full-width workspace when closed.

### Changed

- Keep the current SFTP directory visible and inert while newer directory contents load.
- Ignore stale SFTP directory responses and coalesce repeated refreshes of the same pending path.
- Key completed-transfer retention timers by transfer ID so unrelated progress cannot postpone removal.
- Improve SFTP breadcrumb separator sizing.
- Adapt the tab bar for compact viewports with a dedicated two-row header, stable command placement, touch-accessible tabs, and overflow-free contextual actions.
- Move compact split controls into the command palette while preserving visible desktop split actions.
- Make SSH connection forms respond to their pane width so fields remain usable in compact split layouts.
- Center and constrain compact empty-state copy, and smooth SSH connecting, disconnecting, split-layout, broadcast, settings, and confirmation transitions.

## [0.2.2] - 2026-07-13

### Added

- Add direct SFTP path navigation, visible SSH username, and robust connection-loss recovery.

### Changed

- Return SFTP open and list failures through their corresponding result events for inline navigation feedback.

## [0.2.1] - 2026-07-13

### Added

- Document SFTP file browser feature in README.

## [0.2.0] - 2026-07-13

### Added

- Open an SFTP file browser from any connected terminal tab and browse remote directories over the existing SSH session.
- Upload, download, rename, delete, and create remote folders from a terminal-dense file browser UI with keyboard navigation, drag-and-drop upload, selection toolbar, and transfer queue.
- Stream uploads larger than 25 MB through a dedicated HTTP endpoint while keeping small uploads on Socket.IO.
- Package the rebuilt frontend assets for the SFTP browser.

### Changed

- Track tab type in persisted terminal state so terminal and SFTP tabs can render through the same tab bar and split-pane layout.
