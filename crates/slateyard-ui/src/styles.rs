//! Embedded dark slate theme. No external fonts, CDNs, or network assets.

/// Window background color as RGBA, matching `--bg`.
pub const BACKGROUND_RGBA: (u8, u8, u8, u8) = (14, 17, 22, 255);

/// Return the `<head>` markup that installs the stylesheet.
#[must_use]
pub fn head() -> String {
    format!("<style>{CSS}</style>")
}

/// Complete application stylesheet.
pub const CSS: &str = r#"
:root {
  --bg: #0e1116;
  --panel: #151a21;
  --panel-2: #1b222b;
  --line: #273140;
  --text: #e6edf3;
  --muted: #8b98a8;
  --faint: #5d6b7c;
  --accent: #7cc4ff;
  --ok: #3fb950;
  --warn: #e3b341;
  --danger: #f85149;
  --question: #c297ff;
  --mono: ui-monospace, "SF Mono", "JetBrains Mono", "Cascadia Code", Menlo, Consolas, monospace;
  --sans: system-ui, -apple-system, "Segoe UI", Inter, Roboto, sans-serif;
  color-scheme: dark;
}
* { box-sizing: border-box; }
html, body { margin: 0; height: 100%; background: var(--bg); color: var(--text); font: 14px/1.45 var(--sans); }
#main { height: 100%; }
button { font: inherit; color: inherit; cursor: pointer; }
.mono, code, pre { font-family: var(--mono); font-size: 12.5px; }

.app { display: flex; flex-direction: column; height: 100vh; }
.topbar { display: flex; align-items: center; gap: 16px; padding: 10px 18px; border-bottom: 1px solid var(--line); background: var(--panel); }
.brand { font-weight: 700; letter-spacing: 0.02em; }
.brand span { color: var(--accent); }
.search { position: relative; flex: 0 1 460px; min-width: 200px; }
.search input { width: 100%; background: var(--bg); color: var(--text); border: 1px solid var(--line); border-radius: 7px; padding: 6px 30px 6px 11px; font: inherit; font-size: 13px; outline: none; }
.search input:focus { border-color: var(--accent); box-shadow: 0 0 0 2px rgba(124, 196, 255, 0.15); }
.search input::placeholder { color: var(--faint); }
.search-clear { position: absolute; right: 6px; top: 50%; transform: translateY(-50%); background: none; border: none; color: var(--muted); font-size: 15px; padding: 0 4px; }
.search-clear:hover { color: var(--text); }
.spacer { flex: 1; }
.conn { display: flex; align-items: center; gap: 8px; color: var(--muted); font-size: 12.5px; }
.dot { width: 8px; height: 8px; border-radius: 50%; background: var(--faint); }
.dot.ok { background: var(--ok); box-shadow: 0 0 6px var(--ok); }
.dot.bad { background: var(--danger); }

.tabs { display: flex; gap: 2px; padding: 0 14px; border-bottom: 1px solid var(--line); background: var(--panel); }
.tab { background: none; border: none; border-bottom: 2px solid transparent; padding: 9px 12px; color: var(--muted); display: flex; align-items: center; gap: 7px; }
.tab:hover { color: var(--text); }
.tab.active { color: var(--text); border-bottom-color: var(--accent); }
.count { font-size: 11px; padding: 0 6px; border-radius: 9px; background: var(--panel-2); color: var(--muted); border: 1px solid var(--line); }
.count.hot { background: var(--question); color: #120b1c; border-color: transparent; font-weight: 700; }

.project-strip { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; padding: 8px 18px; border-bottom: 1px solid var(--line); background: var(--bg); }
.strip-label { font-size: 11px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--faint); margin-right: 4px; }
.chip.project { display: inline-flex; align-items: center; gap: 6px; }
.chip.project.on { background: #10301b; border-color: var(--ok); color: var(--text); }
.live-dot { flex: none; width: 7px; height: 7px; border-radius: 50%; background: var(--ok); box-shadow: 0 0 5px var(--ok); }
.chip-count { min-width: 17px; padding: 0 5px; border-radius: 8px; background: #0f2a40; color: var(--accent); font-size: 10.5px; line-height: 15px; text-align: center; font-variant-numeric: tabular-nums; }

.banner { display: flex; align-items: center; gap: 12px; padding: 9px 18px; background: #3a1418; color: #ffd7d5; border-bottom: 1px solid #6e2a2f; }
.banner .msg { flex: 1; font-size: 13px; }
.notice { padding: 8px 18px; background: var(--panel-2); color: var(--muted); border-bottom: 1px solid var(--line); display: flex; gap: 12px; }
.notice .msg { flex: 1; }

.content { flex: 1; overflow: auto; padding: 18px; }
.empty { color: var(--muted); padding: 40px 0; text-align: center; }
.empty.small { padding: 16px 0; font-size: 12.5px; }
.section-title { font-size: 12px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--faint); margin: 18px 0 8px; }
.section-title:first-child { margin-top: 0; }

.btn { background: var(--panel-2); border: 1px solid var(--line); border-radius: 6px; padding: 5px 11px; }
.btn:hover { border-color: var(--accent); }
.btn.primary { background: var(--accent); color: #06121e; border-color: transparent; font-weight: 600; }
.btn:disabled { opacity: 0.45; cursor: default; }
.btn.small { padding: 2px 8px; font-size: 12px; }

.filters { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; margin-bottom: 14px; }
.chip { background: var(--panel); border: 1px solid var(--line); border-radius: 14px; padding: 3px 11px; color: var(--muted); font-size: 12.5px; }
.chip.on { color: var(--text); border-color: var(--accent); background: #12263a; }
.sep { width: 1px; height: 18px; background: var(--line); margin: 0 6px; }
.count-text { margin-left: auto; color: var(--faint); font-size: 12px; }
.section-head { display: flex; align-items: baseline; gap: 12px; justify-content: space-between; }
.section-head .meta { margin: 0; }
.subsection-title { font-size: 11.5px; font-weight: 600; color: var(--muted); margin: 10px 0 6px; }
.strong { font-weight: 600; color: var(--text); }

.scope { display: inline-block; font-size: 11px; padding: 0 7px; border-radius: 9px; font-family: var(--mono); white-space: nowrap; }
.scope.project { background: #13283b; color: #9fd0ff; border: 1px solid #1e3d58; }
.scope.workspace { background: #251a38; color: var(--question); border: 1px solid #3a2a57; }
.link.ref { font-size: 12.5px; }
.link.t3 { font-size: 12px; font-family: var(--sans); text-decoration: none; padding: 0 6px; border: 1px solid #1e3d58; border-radius: 9px; }
.link.t3:hover { background: #12263a; text-decoration: none; }

.callout { display: flex; align-items: center; gap: 12px; padding: 9px 14px; margin-bottom: 14px; border-radius: 8px; border: 1px solid var(--line); background: var(--panel); }
.callout .msg { flex: 1; font-size: 13px; }
.callout.warn { background: #2a2109; border-color: #5a4612; color: #f2d58a; }
.breaker { margin-top: 6px; padding: 6px 10px; border-radius: 6px; background: #3a1418; border: 1px solid #6e2a2f; color: #ffd7d5; font-size: 12.5px; }

.rows { display: flex; flex-direction: column; border: 1px solid var(--line); border-radius: 8px; overflow: hidden; }
.row { display: grid; grid-template-columns: 64px minmax(0, 1fr) 260px; gap: 14px; align-items: center; padding: 10px 14px; background: var(--panel); border-bottom: 1px solid var(--line); cursor: pointer; }
.row:last-child { border-bottom: none; }
.row:hover { background: var(--panel-2); }
.num { font-family: var(--mono); color: var(--accent); }
.title { font-weight: 550; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.meta { display: flex; flex-wrap: wrap; gap: 6px; align-items: center; margin-top: 3px; color: var(--muted); font-size: 12.5px; }
.label { font-size: 11.5px; padding: 0 7px; border-radius: 9px; background: #1f2a37; color: #a9c7e8; }
.branch { font-family: var(--mono); font-size: 12px; color: var(--muted); }
.unclaimed { color: var(--faint); font-size: 12.5px; text-align: right; }
.fleet-row { grid-template-columns: 150px minmax(0, 1fr) 230px 84px; }
.ref-col { display: flex; flex-direction: column; gap: 3px; align-items: flex-start; min-width: 0; }
.ref-col .scope { max-width: 100%; overflow: hidden; text-overflow: ellipsis; }
.lease-head { display: flex; align-items: center; justify-content: space-between; gap: 6px; margin-bottom: 4px; }

.pulse { display: grid; grid-template-columns: repeat(5, minmax(0, 1fr)); gap: 10px; margin-bottom: 16px; }
.kpi { display: flex; flex-direction: column; align-items: flex-start; gap: 1px; min-width: 0; padding: 9px 12px; text-align: left; background: var(--panel); border: 1px solid var(--line); border-radius: 8px; }
.kpi:hover { background: var(--panel-2); border-color: var(--accent); }
.kpi-label { font-size: 11px; text-transform: uppercase; letter-spacing: 0.08em; color: var(--faint); }
.kpi-value { font-size: 22px; font-weight: 650; line-height: 1.2; color: var(--text); font-variant-numeric: tabular-nums; }
.kpi-sub { max-width: 100%; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-size: 12px; color: var(--muted); }
.kpi.live { border-left: 3px solid var(--ok); }
.kpi.hot { background: #1a1626; border-color: #4a3470; }
.kpi.hot .kpi-value { color: var(--question); }
.kpi.warn .kpi-sub { color: var(--warn); }

.toolbar { gap: 5px; }
.toolbar .chip { padding: 2px 10px; font-size: 12px; }
.thread-group + .thread-group { margin-top: 14px; }
.group-head { display: flex; align-items: center; gap: 8px; margin: 0 0 6px 2px; }
.group-name { font-family: var(--mono); font-size: 12.5px; font-weight: 600; color: var(--text); }

.composer { margin-bottom: 14px; padding: 12px 14px; background: var(--panel); border: 1px solid var(--accent); border-radius: 8px; }
.composer-grid { display: grid; grid-template-columns: 160px minmax(0, 2fr) 130px minmax(0, 1fr); gap: 10px; }
.field { display: flex; flex-direction: column; gap: 4px; min-width: 0; font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; color: var(--faint); }
.field input, .field select { min-width: 0; padding: 5px 8px; background: var(--bg); color: var(--text); border: 1px solid var(--line); border-radius: 6px; font: inherit; font-size: 13px; text-transform: none; letter-spacing: normal; outline: none; }
.field input:focus, .field select:focus { border-color: var(--accent); box-shadow: 0 0 0 2px rgba(124, 196, 255, 0.15); }
.field input::placeholder { color: var(--faint); }
.composer .reply-bar { margin-top: 10px; }

.pill-filters { display: flex; flex-wrap: wrap; gap: 4px; margin: -2px 0 8px; }
.pill-filter { padding: 0 8px; background: none; border: 1px solid transparent; border-radius: 9px; font-size: 11.5px; color: var(--faint); }
.pill-filter:hover { color: var(--text); }
.pill-filter.on { background: var(--panel-2); border-color: var(--line); color: var(--text); }

.lease-strip { margin-bottom: 16px; }
.lease-cards { display: grid; grid-template-columns: repeat(auto-fill, minmax(250px, 1fr)); gap: 10px; }
.lease-card { background: var(--panel); border: 1px solid var(--line); border-left: 3px solid var(--question); border-radius: 8px; padding: 9px 12px; display: flex; flex-direction: column; gap: 5px; min-width: 0; }
.lease-card-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.lease-card .meta { margin-top: 0; justify-content: space-between; }

.overview-split { display: grid; grid-template-columns: minmax(0, 1fr) 360px; gap: 18px; align-items: start; }
.activity-col { position: sticky; top: 0; }
.feed { display: flex; flex-direction: column; border: 1px solid var(--line); border-radius: 8px; overflow: hidden; max-height: calc(100vh - 230px); overflow-y: auto; }
.feed-item { padding: 8px 12px; background: var(--panel); border-bottom: 1px solid var(--line); }
.feed-item:last-child { border-bottom: none; }
.feed-head { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.feed-head .when { margin-left: auto; }
.feed-body { margin-top: 3px; font-size: 12.5px; color: var(--muted); overflow-wrap: anywhere; }
.feed-body .actor { margin-right: 2px; }

.badge { display: inline-block; font-size: 11px; font-weight: 600; padding: 1px 7px; border-radius: 4px; text-transform: lowercase; border: 1px solid transparent; }
.badge-open { background: #0f2a40; color: var(--accent); }
.badge-done { background: #10301b; color: var(--ok); }
.badge-muted { background: var(--panel-2); color: var(--muted); border-color: var(--line); }
.badge-warn { background: #33280b; color: var(--warn); }
.badge-danger { background: #3a1418; color: var(--danger); }
.badge-question { background: #2a1d40; color: var(--question); }

.lease { display: flex; align-items: center; gap: 10px; }
.lease-track { flex: 1; height: 6px; border-radius: 3px; background: var(--panel-2); overflow: hidden; border: 1px solid var(--line); }
.lease-fill { height: 100%; transition: width 0.9s linear; }
.lease-fill.lease-ok { background: var(--ok); }
.lease-fill.lease-warn { background: var(--warn); }
.lease-fill.lease-critical, .lease-fill.lease-expired { background: var(--danger); }
.lease-time { font-family: var(--mono); font-size: 12px; min-width: 62px; text-align: right; }
.lease-time.lease-warn { color: var(--warn); }
.lease-time.lease-critical, .lease-time.lease-expired { color: var(--danger); }
.actor { font-family: var(--mono); font-size: 12px; color: var(--text); }

.thread-head { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 14px 16px; margin-bottom: 14px; }
.thread-head h1 { font-size: 19px; margin: 0 0 6px; display: flex; gap: 10px; align-items: baseline; }
.ref-badge { font-family: var(--mono); font-size: 14px; color: var(--accent); background: #12263a; border: 1px solid #1e3d58; padding: 1px 9px; border-radius: 6px; white-space: nowrap; }
.back-bar { margin-bottom: 12px; }
.kv { display: grid; grid-template-columns: 90px minmax(0, 1fr); gap: 4px 12px; margin-top: 10px; font-size: 12.5px; }
.kv .k { color: var(--faint); }
.kv .v { font-family: var(--mono); overflow-wrap: anywhere; }
.attempts { display: flex; gap: 6px; flex-wrap: wrap; margin-top: 10px; }
.attempt { font-size: 12px; padding: 3px 8px; border-radius: 6px; background: var(--panel-2); border: 1px solid var(--line); display: flex; gap: 6px; align-items: center; }

.timeline { display: flex; flex-direction: column; gap: 10px; }
.card { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 10px 14px; border-left: 3px solid var(--line); }
.card-head { display: flex; gap: 8px; align-items: center; font-size: 12px; color: var(--muted); margin-bottom: 6px; }
.card-type { font-family: var(--mono); color: var(--text); }
.card-body { white-space: pre-wrap; overflow-wrap: anywhere; }
.card.note { border-left-color: #3b4b5f; }
.card.status { border-left-color: var(--accent); }
.card.result { border-left-color: var(--ok); }
.card.result.failing { border-left-color: var(--danger); }
.card.question { border-left-color: var(--question); background: #1a1626; }
.card.handoff { border-left-color: var(--warn); }
.card.denied { border-left-color: var(--danger); background: #1f1215; }
.pills { display: flex; gap: 6px; margin: 4px 0; flex-wrap: wrap; }
.pill { font-size: 11.5px; padding: 1px 8px; border-radius: 9px; font-family: var(--mono); }
.pill.pass { background: #10301b; color: var(--ok); }
.pill.fail { background: #3a1418; color: var(--danger); }
.pill.neutral { background: var(--panel-2); color: var(--muted); }
pre.json { margin: 0; padding: 10px; background: #0b0e12; border: 1px solid var(--line); border-radius: 6px; overflow: auto; color: #c9d4df; }

.reply { margin-top: 16px; background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 12px; }
.reply textarea { width: 100%; min-height: 70px; resize: vertical; background: var(--bg); color: var(--text); border: 1px solid var(--line); border-radius: 6px; padding: 8px; font: inherit; }
.reply-bar { display: flex; align-items: center; gap: 10px; margin-top: 8px; color: var(--muted); font-size: 12px; }
.reply-bar .grow { flex: 1; }
.error-text { color: var(--danger); }

.attention-item { display: grid; grid-template-columns: 150px minmax(0, 1fr) 160px; gap: 14px; align-items: center; padding: 10px 14px; background: var(--panel); border-bottom: 1px solid var(--line); }
.attention-item:last-child { border-bottom: none; }
.link { background: none; border: none; color: var(--accent); padding: 0; font-family: var(--mono); }
.link:hover { text-decoration: underline; }
.when { color: var(--faint); font-size: 12px; text-align: right; }

.session { display: grid; grid-template-columns: minmax(0, 1fr) 220px 90px; gap: 14px; align-items: center; padding: 12px 14px; background: var(--panel); border-bottom: 1px solid var(--line); }
.session:last-child { border-bottom: none; }
.session-title { display: flex; align-items: center; gap: 8px; }
.path { font-family: var(--mono); font-size: 12px; color: var(--muted); overflow-wrap: anywhere; }
.attach-panel { margin-top: 14px; background: var(--panel); border: 1px solid var(--accent); border-radius: 8px; padding: 12px 14px; }
.terminal-tail { margin: 8px 0 0; padding: 8px 10px; max-height: 9.5em; overflow: auto; font-family: var(--mono); font-size: 11px; line-height: 1.3; color: var(--muted); background: #0b0e12; border: 1px solid var(--line); border-radius: 6px; white-space: pre; user-select: text; }
.attach-cmd { display: block; user-select: all; padding: 9px 10px; margin: 8px 0; background: #0b0e12; border: 1px solid var(--line); border-radius: 6px; overflow-wrap: anywhere; }
.actions { display: flex; gap: 8px; align-items: center; flex-wrap: wrap; }

.split { display: grid; grid-template-columns: 340px minmax(0, 1fr); gap: 18px; align-items: start; }
.list { border: 1px solid var(--line); border-radius: 8px; overflow: hidden; }
.list-item { display: flex; justify-content: space-between; gap: 8px; align-items: center; padding: 8px 12px; background: var(--panel); border-bottom: 1px solid var(--line); cursor: pointer; }
.list-item:last-child { border-bottom: none; }
.list-item:hover { background: var(--panel-2); }
.list-item.on { background: #12263a; }
.list-item.static { cursor: default; flex-direction: column; align-items: stretch; }
.list-item.static:hover { background: var(--panel); }
.inspector { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 14px; min-height: 120px; }
.inspector h2 { margin: 0 0 6px; font-size: 16px; font-family: var(--mono); }
pre.source { margin: 10px 0 0; padding: 12px; background: #0b0e12; border: 1px solid var(--line); border-radius: 6px; overflow: auto; max-height: 460px; color: #d5dee8; }
.runs { display: flex; flex-direction: column; gap: 4px; margin-top: 6px; }
.run { display: flex; gap: 8px; align-items: baseline; font-size: 12px; color: var(--muted); }
.run .err { color: var(--danger); overflow-wrap: anywhere; }
.list-item.builtin { border-left: 3px solid var(--question); }
.pkg-name { display: flex; align-items: center; gap: 8px; min-width: 0; }
.item-head { display: flex; align-items: center; gap: 8px; flex-wrap: wrap; }

.starter-grid { display: grid; grid-template-columns: repeat(auto-fill, minmax(280px, 1fr)); gap: 10px; }
.starter-card { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 12px 14px; display: flex; flex-direction: column; gap: 6px; }
.starter-head { display: flex; align-items: center; gap: 6px; flex-wrap: wrap; }
.starter-name { color: var(--question); font-weight: 600; margin-right: auto; }
.starter-title { font-weight: 600; }
.starter-desc { color: var(--muted); font-size: 12.5px; flex: 1; }
.starter-card .actions { margin-top: 4px; }

.trigger-cols { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 18px; align-items: start; }
.preview-box { margin: 16px 0; background: var(--panel); border: 1px solid var(--accent); border-radius: 8px; padding: 12px 14px; }
.preview-head { display: flex; align-items: center; gap: 8px; }
.mutations { margin: 0; padding-left: 20px; font-family: var(--mono); font-size: 12.5px; color: var(--text); }
.digest { margin-top: 8px; }
.digest summary { cursor: pointer; color: var(--accent); font-size: 12.5px; }
.digest pre.json, .preview-box pre.json { max-height: 320px; margin-top: 6px; }

.chip.notify { font-size: 12px; padding: 2px 10px; }

.mention { font-family: var(--mono); font-size: 12px; color: var(--question); }
.badge.reaction { text-transform: none; }
.card-context { margin-top: 6px; padding: 6px 10px; border-left: 2px solid #4a3470; color: var(--muted); font-size: 12.5px; white-space: pre-wrap; overflow-wrap: anywhere; }
.choice-row { display: flex; flex-wrap: wrap; gap: 6px; margin-top: 8px; }
.btn.choice { white-space: nowrap; }

.modal-backdrop { position: fixed; inset: 0; z-index: 40; display: flex; align-items: center; justify-content: center; padding: 24px; background: rgba(4, 6, 9, 0.66); }
.modal { width: min(560px, 100%); max-height: calc(100vh - 48px); overflow: auto; background: var(--panel); border: 1px solid #4a3470; border-radius: 10px; padding: 16px 18px; box-shadow: 0 18px 48px rgba(0, 0, 0, 0.55); }
.modal-head { display: flex; align-items: center; gap: 10px; margin-bottom: 10px; }
.modal-head .meta { margin: 0; }
.modal-question { font-size: 15px; line-height: 1.5; white-space: pre-wrap; overflow-wrap: anywhere; }
.modal-reply { margin-top: 14px; padding: 0; border: none; background: none; }
.modal .reply-bar .link.ref { font-family: var(--sans); font-size: 12.5px; }

.toasts { position: fixed; right: 18px; bottom: 18px; z-index: 30; display: flex; flex-direction: column; gap: 10px; width: 340px; }
.toast { background: var(--panel-2); border: 1px solid #4a3470; border-left: 3px solid var(--question); border-radius: 8px; padding: 10px 12px; box-shadow: 0 10px 28px rgba(0, 0, 0, 0.5); }
.toast-title { font-weight: 600; margin-bottom: 3px; }
.toast-body { font-size: 12.5px; color: var(--muted); margin-bottom: 8px; overflow-wrap: anywhere; }

.kpi.static { cursor: default; }
.kpi.static:hover { background: var(--panel); border-color: var(--line); }
.pulse.stats-pulse { grid-template-columns: repeat(4, minmax(0, 1fr)); margin-top: 8px; }
.stats-cols { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); gap: 14px; align-items: start; margin-top: 14px; }
.stats-panel { background: var(--panel); border: 1px solid var(--line); border-radius: 8px; padding: 12px 14px; min-width: 0; }
.stats-panel > .subsection-title:first-child { margin-top: 0; }
.panel-head { display: flex; align-items: center; justify-content: space-between; gap: 12px; flex-wrap: wrap; }
.panel-head .subsection-title { margin: 0; }
.legend { display: flex; gap: 12px; flex-wrap: wrap; font-size: 11.5px; color: var(--muted); }
.legend-item { display: inline-flex; align-items: center; gap: 5px; }
.swatch { width: 9px; height: 9px; border-radius: 2px; }
.s-threads { background: var(--accent); }
.s-cards { background: var(--question); }
.s-leases { background: var(--ok); }
.s-auto { background: var(--warn); }
.s-ok { background: var(--ok); }
.s-fail { background: var(--danger); }

.chart { display: flex; align-items: stretch; gap: 6px; height: 170px; margin-top: 12px; padding-top: 6px; border-bottom: 1px solid var(--line); }
.chart-day { flex: 1; min-width: 0; display: flex; flex-direction: column; align-items: stretch; }
.chart-day:hover { background: rgba(124, 196, 255, 0.05); border-radius: 4px; }
.chart-bars { flex: 1; display: flex; align-items: flex-end; justify-content: center; gap: 2px; padding: 0 2px; }
.chart-bar { flex: 1; max-width: 9px; min-height: 0; border-radius: 2px 2px 0 0; }
.chart-label { text-align: center; font-family: var(--mono); font-size: 10.5px; color: var(--faint); padding: 4px 0 2px; white-space: nowrap; overflow: hidden; }

.stat-row { display: block; width: 100%; text-align: left; padding: 8px 10px; margin-top: 6px; background: var(--bg); border: 1px solid var(--line); border-radius: 7px; }
.stat-row:hover { border-color: var(--accent); }
.stat-row.on { border-color: var(--ok); background: #0f1f16; }
.stat-row-head { display: flex; align-items: center; justify-content: space-between; gap: 8px; }
.stat-row-meta { display: flex; flex-wrap: wrap; gap: 10px; margin-top: 5px; font-size: 12px; color: var(--muted); }
.bar-track { position: relative; flex: 1; height: 7px; margin-top: 6px; border-radius: 4px; background: var(--panel-2); border: 1px solid var(--line); overflow: hidden; display: flex; }
.bar-fill { height: 100%; background: var(--accent); }
.split-track .bar-fill { border-radius: 0; }
.ok-text { color: var(--ok); }
.warn-text { color: var(--warn); }

.hbar { display: grid; grid-template-columns: 130px minmax(0, 1fr) 130px; gap: 10px; align-items: center; margin-top: 7px; font-size: 12.5px; }
.hbar .bar-track { margin-top: 0; }
.hbar-label { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.hbar-value { color: var(--muted); text-align: right; font-variant-numeric: tabular-nums; }

.leaderboard { width: 100%; border-collapse: collapse; font-size: 12.5px; }
.leaderboard th { text-align: left; font-weight: 600; font-size: 11px; text-transform: uppercase; letter-spacing: 0.06em; color: var(--faint); padding: 4px 6px; border-bottom: 1px solid var(--line); }
.leaderboard td { padding: 6px; border-bottom: 1px solid var(--line); }
.leaderboard tr:last-child td { border-bottom: none; }
.leaderboard .num-col { text-align: right; font-variant-numeric: tabular-nums; }

.doc-summary { margin: 6px 0 10px; padding: 8px 12px; border-left: 3px solid var(--question); background: #1a1626; border-radius: 0 6px 6px 0; color: var(--text); font-size: 13px; white-space: pre-wrap; }
.run-form { margin-top: 14px; padding: 10px 12px; border: 1px solid var(--line); border-radius: 8px; background: var(--bg); }
.run-form .subsection-title { margin-top: 0; }
.run-form-grid { display: grid; grid-template-columns: 200px minmax(0, 1fr); gap: 10px; margin-bottom: 8px; }
.run-form textarea.args { min-height: 64px; resize: vertical; padding: 6px 8px; background: var(--panel); color: var(--text); border: 1px solid var(--line); border-radius: 6px; font-family: var(--mono); font-size: 12.5px; text-transform: none; letter-spacing: normal; outline: none; }
.run-form textarea.args:focus { border-color: var(--accent); }
.inspector .preview-box { margin: 12px 0 0; }

@media (max-width: 1100px) {
  .stats-cols, .run-form-grid { grid-template-columns: minmax(0, 1fr); }
  .pulse.stats-pulse { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .overview-split, .trigger-cols, .split { grid-template-columns: minmax(0, 1fr); }
  .pulse { grid-template-columns: repeat(3, minmax(0, 1fr)); }
  .composer-grid { grid-template-columns: repeat(2, minmax(0, 1fr)); }
  .activity-col { position: static; }
  .fleet-row { grid-template-columns: 120px minmax(0, 1fr) 200px; }
  .fleet-row .when { display: none; }
}
"#;
