# AGENTS.md

## Project

Rust desktop app with a Tauri 2 GUI. Purpose: convenience operations for a target course platform (fetch exercise answers, auto-watch videos, one-click exercise submission).

- The target platform, login flow, and API endpoints are **not documented by
  the platform**. The endpoints this project uses were verified live against a
  real student session and are documented in `README.md`. Re-verify them when
  the platform changes; do not invent new endpoints.
- Rust logic should stay separate from Tauri/UI code so it can be tested without launching the GUI.

## Current state

- The product is the Tauri 2 desktop GUI (`src-tauri/`, `ui/`) backed by the independent Rust core (`src/`).
- The core supports SmartCourse, Zhihuishu, and Ulearning. Tests use fixtures and local mock servers.
- The GUI uses isolated official login windows, remembers the last verified
  login for the next start (`src-tauri/src/session.rs`), emits progress events,
  and permits one job at a time. Risky operations default to dry-run.
- `ui/src/mock.ts` provides demo data for development outside Tauri.
- CI checks the core, desktop UI, and Windows GUI. Releases publish NSIS and MSI installers.

## Commands

Run from the repo root in PowerShell:

- `npm install`
- `npm run tauri dev` / `npm run tauri build`
- `npm run build`
- `cargo test -p hust-course-hack`
- `cargo test -p hust-course-hack-gui` (run `npm run build` first)
- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets -- -D warnings`
- Debug builds only: `HCH_DEBUG_LOGIN=hust` (or `zhihuishu`, `ulearning`,
  `unreachable`) before `npm run tauri dev` opens a login window at startup
  and logs `[debug] main window: … | login window: …` lines describing what
  the windows contain. Use it to exercise the login flow without clicking; an
  occluded window is not painted, so read the log instead of a screenshot.
- Debug builds only: `HCH_DEBUG_EXAM=<recruitId>,<courseId>,<examId>` before
  `npm run tauri dev` opens that homework's attempt window once a Zhihuishu
  session is available and stops at the answer plan (nothing is clicked).

## Conventions

- Do not commit platform credentials, cookies, tokens, or captured authenticated responses.
- The HTTP stack is `reqwest` + `tokio`; keep new network code behind
  `SmartCourseClient` so tests can use fixtures instead of a live session.
- Signed video URLs from `/ananas/status` expire; fetch them fresh instead of
  persisting them as permanent links.
- Quiz submission tokens (`workAnswerId`, `workRelationId`, `enc_work`) are
  page-bound: re-fetch the answering page for every submit instead of caching
  them in a plan or on disk. Reuse `form#form1`'s action verbatim; do not
  reconstruct its `token`/encrypted `totalQuestionNum` query. Never submit a
  work whose plan is incomplete (`missing_question_ids` / `errors` non-empty).
- Fill-in answers must keep both `answer{id}{n}` (mobile handler) and
  `answerEditor{id}{n}` (web textarea name); free-text keeps
  `answer{id}` + `answerEditor{id}`. `answerwqbid` keeps the page's trailing
  comma.
- The GUI uses the embedded `DEFAULT_ANSWER_BANK_JSON`. When
  `test-data/answer-bank.json` changes, rebuild the app; there is intentionally
  no runtime file picker for the bank. Keep the bank out of logs and never print
  course/answer values unnecessarily.
- The video report signature (`md5("[clazzId][userid][jobid][objectId][playingTime*1000][d_yHJ!$pdA~5][duration*1000][clipTime]")`)
  and the `/a/{cpi}/{dtoken}` path are verified against a real HAR. If the
  platform changes them, update `src/playback.rs` and its tests; do not hardcode
  a captured `dtoken`/`otherInfo`.
- Document (PDF) completion uses the platform's own document job protocol:
  fetch `GET /mooc-ans/phone/wxcard` for the card, read the attachment's
  `jtoken` from `window.AttachmentSetting`, then call
  `GET /mooc-ans/job/document` with `jobid`, `knowledgeid`, `courseid`,
  `clazzid`, `jtoken`, `checkMicroTopic`, `microTopicId` and
  `courseEngineInfo`. Only `status: true` counts as completed; never paint a
  completion locally. This is the request the H5 PDF viewer's `finishJob()`
  sends, ported from Chaoxing's official client (`flutter_chaoxing` 0.4.2).
  Live-verified on 2026-11-07: `phone/wxcard` returned the attachment
  `jtoken` and all 49 documents of the English course reported
  `status: true`. If the platform changes the shape, investigate the viewer
  protocol and update `src/documents.rs`. Office/WPS files may use a different viewer and job.
- Keep Tauri commands thin: session/state bookkeeping, progress events, and
  file IO only. All HTTP and parsing stays in the `hust_course_hack` crate.
- GUI authentication must go through the isolated login window
  (`src-tauri/src/login.rs`). Do not add cookies.txt or pasted-Cookie-header
  import to the GUI.
- macOS login specifics (verified live on 2026-10-30): the HUST entry is the
  portal root `https://smartcourse.hust.edu.cn/` — the platform's SSO chain
  (portal → `/sso/login/3rd` → HUST CAS → back) sets the Chaoxing identity
  cookies (`_uid`/`vc`/`vc2`/`vc3` on `.hust.edu.cn`) that the course-list API
  requires, and the old `/passport` entry no longer yields a session the API
  accepts. Cookie capture reads the webview's whole cookie store and
  domain-matches itself: wry's `cookies_for_url` on macOS drops parent-domain
  cookies by exact-string domain comparison, and WKWebView strips the leading
  dot from dot-domain cookies, so a cookie whose domain is a proper suffix of
  a requested host is treated as a domain cookie. Login checks retry with
  fresh cookies, fall back to navigation-style headers for the HUST course
  list, and finally navigate the login webview to the course-list URL once.
- `ScopeAwareJar` (`src/cookie.rs`) is a `reqwest` cookie store with browser
  identity semantics (name + domain + host-only flag + path): reqwest's
  built-in Jar merges same-name cookies of different scopes, which breaks the
  platforms' portal/sub-app cookie pairs (`JSESSIONID`, `route`).
  For response cookies, `Max-Age` takes precedence over `Expires`. A zero or
  negative age deletes only the matching cookie identity, and a positive age
  sets the expiry relative to when the response arrives.
- Cookie values must never cross the IPC boundary. The frontend only sees
  `SessionInfo { cookieSource, cookieCount }`; do not add commands that return
  cookie contents.
- The login webview follows the *system* proxy while the core HTTP clients
  connect directly, so a proxy that is configured but not running leaves every
  command working and the login page blank (seen live on 2026-11-24: the proxy
  client started after the app; WebKit failed with -1004 and reported no
  page-load event). `commands::open_login_window` runs
  `netcheck::login_network_problem` first and refuses to open the window with
  an explanation. `login.rs` additionally shows a banner with a retry button
  when the window gets no committed page within 12 s: wry reports `Started`
  only when a page commits on macOS/Linux. WebView2 reports `Finished` for
  failed navigations and draws its own error page, so there the banner only
  covers loads that never complete.
- Remembered login (`src-tauri/src/session.rs`): after the login window
  verifies a session, its cookie records are written to
  `remembered-session.json` in the app data directory (owner-only, replaced
  atomically). On start `session::restore` re-checks them through
  `login::session_from_cookies`. Zhihuishu restore builds and verifies the
  client from scoped records via `zhs_client_from_records` so each exam engine
  receives its own `JSESSIONID`.
  Accepted → `session-changed`; refused by a reachable platform → file deleted
  and "上次保存的登录已失效"; an unusable file (unreadable, or nothing but
  cookies that expired since) → the same message, never a silent drop;
  platform unreachable → file kept for a later start. `disconnect` always deletes the file. The UI asks `restore_status` at
  boot instead of relying on `session-restore-failed` alone, because a fast
  restore ends before the UI listens. The file is permission-protected, not
  encrypted: Keychain sealing was left out because an ad-hoc signed build is a
  new keychain client after every rebuild.
- The exam window's own sign-in (Zhihuishu passport + exam engines) is
  remembered the same way in `remembered-exam-session.json`
  (`session::remember_exam` / `load_exam`; cleared by `disconnect` together
  with the main session). WebKit drops session cookies when the app exits, so
  on macOS every start used to begin with a login prompt in the exam window;
  `seed_exam_signin` puts the remembered session cookies back before the
  window's first navigation (a worker thread: the cookie store answers on the
  main thread).
- A new Tauri command needs three edits: `generate_handler!` in `lib.rs`, the
  `AppManifest::commands` list in `src-tauri/build.rs`, and
  `allow-<command>` in `src-tauri/capabilities/default.json`. Without all
  three the IPC call fails with "not allowed. Command not found".
- Zhihuishu exam window on macOS: wry ignores `data_directory`, so without
  more every window shared the app's default WebKit store — which the login
  window clears when it closes, taking the exam sign-in with it. The exam
  window therefore gets its own store through
  `WebviewWindowBuilder::data_store_identifier` (`EXAM_DATA_STORE_ID`, macOS
  14+; older systems fall back to the shared store). The 知到 web session does
  not log the exam system in: with all of it seeded,
  `studentExam/gologin/login` still sends the page to the passport login page
  (checked live on 2026-11-26). The user signs in once inside the exam window;
  the sign-in is then remembered (see "remembered-exam-session.json" above).
- `zhs_exam_attempt.js` drives the platform's answer page. Its markup and
  behaviour were read from the page's own Vue bundle (chunk `1.js` of
  `stuExamWeb`) on 2026-11-27 and cross-checked against the class counts of
  the live DOM: every question is an `.examPaper_subject` inside a wrapper
  hidden with `display: none` unless current (one question per screen), the
  options are `.subject_node > .nodeLab` rows whose (hidden) checkbox/radio
  carries the selection, the letter is `span.mr10`, the question id is in
  `span[id^="anchor_"]` (the API question id) and 「下一题」 saves the answer
  and only then moves on. Single-choice and judge rows ignore a click within
  3 s of the previous one, so `setOption` checks the input's `checked` and
  retries; radio rows are never clicked to deselect (that click selects).
  A save answered with `-12` makes the page pop its own captcha and resend
  after the user passes it, which is why the flow only waits for the widget.
  「提交作业」 confirms only when questions are left unanswered; the script
  then stops and leaves the dialog to the user instead of confirming.
  Until 2026-11-27 the reading selectors matched nothing of this and
  「自动作答并提交」 did nothing. `zhs_exam_webview_plan` also returns
  `paperTotal`/`paperResolved` (bank coverage of the whole paper) so the panel
  can say up front whether a strict run will get through. The script reports
  its steps to the exam log as `[attempt]` lines (`trace`; never answer text)
  and `window.__ZHS_ATTEMPT__.inspect()` returns what it currently reads.
  `questionNumber()` reads the visible question's number: every question stays
  in the DOM, so the first `.subject_num` is always question 1.
- The exam engine's sign-in chain ends on documents of its own:
  `…/gologin/login…` (entry, then the CAS callback that carries a `ticket`)
  and a blank landing document `…/gologin/<encoded target>`. The landing
  document did not bounce back to the paper on its own (seen live on
  2026-11-27 and 2026-11-28: the session was already valid and the window sat
  there white for 27 minutes while the handler logged "still waiting for the
  manual login"). `exam_sso_stage` classifies them; they are never treated as
  login pages. Each gets a grace period (`EXAM_SSO_HOP_GRACE`, 2.5 s;
  `EXAM_SSO_ENTRY_GRACE`, 15 s) and, if the window is still on it, the exam
  window's cookies are merged into the app session and the window navigates
  back to the paper, at most `EXAM_SSO_RESUME_LIMIT` times; then it explains
  itself. Sign-in URLs are logged through `url_without_query`: the callback's
  query carries the CAS `ticket`.
- `student/lookHomework` answers `code -1` for a homework that was never
  started, so `paperTotal: 0` from `zhs_exam_webview_plan` is normal for a
  pending homework and not a session problem; the reason is written to the
  exam log.
- `tauri-plugin-dialog` replaces `window.confirm` / `window.alert` with
  async functions in every window (both end in `plugin:dialog|message`). A
  bare `window.confirm(...)` is therefore a promise — always truthy — and a
  `if (!ok) return;` after it never stops anything. In the main window
  (`dialog:default` grants `message`), `await window.confirm(...)` is a real
  confirmation. The exam windows have no dialog permission, so
  `zhs_exam_attempt.js` asks with its own in-page `askUser` box and must never
  call `window.confirm`.
- `DIAGNOSTIC_SCRIPT` paints its loading panel as soon as the document has a
  root element instead of waiting for `DOMContentLoaded`: the exam shell
  blocks its parser on about twenty scripts in `<head>`, so on a bad network
  `DOMContentLoaded` — and with it `<body>` — is minutes away and the window
  would stay white. The panel says so after 30 s; `%LOG_HINT%` is replaced
  with this machine's exam log path. Before the first navigation the window
  runs `netcheck::login_network_problem` (the webview follows the system
  proxy, the app's own HTTP does not) and shows the explanation instead of
  navigating into a blank page; 「重新加载」 in an error panel goes back to the
  paper (`show_exam_error_for`), not to the `about:blank` it was painted on.
- Answering with a large language model is opt-in
  (`src/zhihuishu/ai_answer.rs`, `src-tauri/src/ai_config.rs`): nothing is
  sent anywhere until the user enters an OpenAI-compatible endpoint, a model
  and an API key and switches it on. The key lives in `ai-answer-config.json`
  (owner-only) and never crosses the IPC boundary — the UI only gets
  `hasKey` — nor appears in logs or error text. `answer_question` sends the
  question's type, stem and options only. Redact the API key before including
  any provider response snippet in an error, including malformed HTTP 200
  responses. `match_reply` accepts option letters and requires exactly one
  for single-choice questions. A true/false reply must match an unambiguous
  answer form in full. Uncertain or conflicting replies leave the question
  unresolved. `zhs_exam_webview_plan` asks it for the
  questions the bank cannot answer and reports them as `aiAnswered`
  (`aiEnabled` tells the page the rest can be answered too); the page asks for
  confirmation before a run that relies on it. Keep its tests on the local
  mock endpoint (`tests/ai_answer_mock.rs`), never a real key.
- A captcha only counts when a widget is rendered and is the topmost element
  at its centre (`captchaVisible`). Never detect it from page text: the
  paper's own instructions match `请点击.*验证`, which parked the script in
  "complete the captcha" while the paper was already showing (seen live on
  2026-11-24). The platform serves Tencent 防水墙 sliders as well as NetEase
  ones, and `zhs_exam_solve_captcha` is a stub, so a real captcha is completed
  by hand and the flow resumes where it paused (`waitForCaptcha`).
- `Webview::cookies_for_url` / `cookies` deadlock when called from a synchronous
  command or event handler on Windows. Read them from a blocking worker thread
  (the login path uses `spawn_blocking`).
- Tauri commands that create windows must be `async`. A synchronous command
  runs on the main thread, and `WebviewWindowBuilder::build` waits for the main
  event loop, which deadlocks and leaves the new window blank and "not
  responding".
- The login webview must keep using a per-login temporary data directory, and
  the directory must be removed when the window is destroyed. If you change the
  login flow, verify that no platform cookies remain under the app's WebView2
  profile.
- The login window is intentionally excluded from
  `src-tauri/capabilities/default.json`; it must not get Tauri IPC permissions.
- GUI DTOs use camelCase via `#[serde(rename_all = "camelCase")]`; the core
  models stay snake_case. Update `ui/src/types.ts` whenever a model changes.
- Long-running GUI work emits `job-progress` events and must go through
  `AppState::begin_job` so only one job runs; new jobs should honor
  `cancel_job` where practical.
- Keep `ui/src/mock.ts` demo-only. It must not be required at runtime under
  Tauri, and it must never fake a server-confirmed video completion.
- New Tauri plugins need both a Rust `.plugin(...)` registration and the
  matching permission in `src-tauri/capabilities/default.json`.
- Tauri 2 is the agreed major version. Confirm before bumping majors.
- Releases are cut from GitHub Actions, not from a local machine: bump the
  version in `Cargo.toml`, `src-tauri/Cargo.toml`, `src-tauri/tauri.conf.json`
  and `package.json` together, then push a `vX.Y.Z` tag. Keep those four in
  sync; `release.yml` refuses to build when they disagree with the tag. Never
  commit build output (`ui/dist`, `release-assets/`) or installer binaries.
- Zhihuishu protocol constants (module ids, fixed IV, XOR keys, API bases and
  paths) live in `src/zhihuishu/mod.rs`. Fetch the meet module key at runtime
  through the `c/has` handshake instead of hardcoding it, and keep the protocol
  notes in `docs/zhihuishu-miaoshua-plan.md` in sync when the platform changes.
- Zhihuishu jobs are high-risk: keep dry-run the default, randomize meet
  coverage (90–100%), pace minute reports (2–6 s), poll
  `cheat/exceptionActionDetail` as a circuit breaker, and never log cookies,
  `secretStr`, `sdsew` or `paramSecret` values.
- Keep Zhihuishu network code behind `ZhsClient`; tests must use
  `ZhsEndpoints`/`with_cookie_jar_and_endpoints` with the local mock server
  (`tests/zhs_mock.rs`) and never a live session.
- Ulearning protocol constants (DES key `12345678`, API/web bases, cookie name
  `AUTHORIZATION`) live in `src/ulearning/mod.rs`; the `AUTHORIZATION` token is
  read from cookies and sent as both `Authorization` and `UA-AUTHORIZATION`
  headers — never log it and never return it over IPC.
- Ulearning sync bodies are DES-ECB encrypted; keep `src/ulearning/cipher.rs`
  accurate, and never add the
  plaintext token or sync body to logs. Server reply `2` means cheat detection:
  stop the whole batch immediately (`run_watch` returns `CircuitBroken`).
- Ulearning directory/page fields come from the public player JS (no captured
  fixture); keep the tolerant parsing in `src/ulearning/parse.rs` and ask for a
  live capture before removing aliases. Keep dry-run the default and 3–5 s
  pacing on real runs.
