#!/usr/bin/env swift
// Run from the project root with swift scripts/test-ui.swift.
import AppKit
import WebKit

let fixture = #"""
const mock = {
  calls: [], logs: [], errors: [],
  update: {current_version:"1.0.0", available_version:null, release_url:null, checked_at:null,
           phase:"idle", method:"standalone", error:null},
  snapshot: {
    summary: {revision:1, active_deployments:2, total_pinned:2, pinned_running:2, attention_count:0,
              total_memory_mb:24, total_cpu_percent:1, docker_available:false},
    deployments: ["Gateway", "Background Worker"].map((name, i) => ({
      key:"reg:"+i, registry_id:String(i), name, group_name:name, source:"process",
      pinned:true, status:"running", pid:100+i, started_at:"first", primary_port:8000+i,
      ports:[{port:8000+i, bind_addr:"127.0.0.1"}], url:"http://localhost:"+(8000+i),
      cpu_percent:0.5, memory_mb:12, uptime_secs:30, command:"server", start_cmd:"server",
      framework:"Express", cwd:"/tmp/fixture", tags:[], process_chain:[]
    })),
    events:[]
  }
};
window.mock = mock;
Object.defineProperty(navigator, "clipboard", {value:{writeText:async text => { mock.copied = text; }}});
window.addEventListener("error", e => mock.errors.push(e.message));
window.addEventListener("unhandledrejection", e => mock.errors.push(String(e.reason)));
window.ipc = {postMessage(raw) {
  const {id, cmd, payload} = JSON.parse(raw);
  mock.calls.push({cmd, payload});
  const reply = data => window.__deploydeckResolve({id, ok:true, data});
  switch (cmd) {
    case "set_appearance": return reply({});
    case "get_update_status": return reply(mock.update);
    case "check_for_updates": mock.finishCheck = reply; return;
    case "install_update":
      mock.failInstall = error => window.__deploydeckResolve({id, ok:false, error});
      return;
    case "open_url": return reply({});
    case "set_settings":
      Object.assign(mock.snapshot.summary, payload);
      window.__deploydeckSnapshot(mock.snapshot);
      return reply(payload);
    case "get_snapshot": window.__deploydeckSnapshot(mock.snapshot); return reply(null);
    case "inspect": return reply({
      key:payload.key, open_files:[], log_sources:[{id:"sample", label:"sample.log"}],
      env_vars:[{key:"PASSWORD", sensitive:true, value:payload.reveal_secrets ? "revealed-fixture" : ""}]
    });
    case "read_logs": return mock.logs.push({key:payload.key, reply});
    case "get_registry": return reply({...mock.snapshot.deployments[0], id:"0", auto_check:true,
      match_port:9000, match_cmd:"server", match_cwd:null, health_url:null, health_interval_secs:77});
    case "upsert_registry": return reply(payload);
    default: mock.errors.push("Unexpected IPC: "+cmd); return reply({});
  }
}};
"""#

let checks = #"""
const $ = q => document.querySelector(q);
const check = (pass, message) => { if (!pass) throw new Error(message); };
const row = i => $('.t-row[data-key="reg:'+i+'"]');
const tab = name => $('[data-tab="'+name+'"]').click();
const calls = cmd => mock.calls.filter(c => c.cmd === cmd);
const settle = () => new Promise(resolve => setTimeout(resolve, 0));
const focused = q => document.activeElement.matches(q);
const press = (key, options = {}) => !document.activeElement.dispatchEvent(
  new KeyboardEvent("keydown", {key, bubbles:true, cancelable:true, ...options}));
const onlyTabStop = () => {
  const buttons = [...document.querySelectorAll(".t-row button")].filter(b => b.tabIndex === 0);
  check(buttons.length === 1 && buttons[0].matches(".t-main"), "List is missing its single Tab stop");
  return buttons[0];
};

check(innerWidth === width, "Unexpected viewport "+innerWidth);
check(calls("get_update_status").length === 1 && !calls("check_for_updates").length,
      "Opening the window repeated the native update check");
if (width === 920) {
  check(focused("#software-update") && !window.__initialMenu, "Cold menu action lost the update section");
  $('[data-view="active"]').click();
}
check(row(0) && row(1), "Initial list did not render");
onlyTabStop().focus();
press("ArrowDown");
check(row(1).contains(document.activeElement) && row(1).classList.contains("selected"), "ArrowDown lost selection");
const sorted = JSON.parse(JSON.stringify(mock.snapshot));
sorted.deployments.reverse();
window.__deploydeckSnapshot(sorted);
check(row(1).contains(document.activeElement), "Reordering stole keyboard focus");
sorted.deployments[0].status = "degraded";
window.__deploydeckSnapshot(sorted);
check(onlyTabStop() === document.activeElement && row(1).contains(document.activeElement), "Status change stole keyboard focus");
press("F10", {shiftKey:true});
check(focused('[role="menuitem"][data-ctx="open"]'), "Keyboard menu did not focus the first action");
press("ArrowUp");
check(focused('[data-ctx="pin"]'), "Action menu did not wrap");
press("Escape");
check(onlyTabStop() === document.activeElement && !$("#ctx-menu.open"), "Menu did not return focus");
window.__deploydeckSnapshot(mock.snapshot);
press("Home");
press("ArrowRight");
check(focused("#tab-overview"), "ArrowRight did not enter the inspector");
press("ArrowRight");
check(focused("#tab-health") && $("#insp-body").getAttribute("aria-labelledby") === "tab-health" &&
      !!$('#tab-health[aria-selected="true"][tabindex="0"]'), "Inspector tab navigation lost focus or state");
press("ArrowLeft");
press("Escape");
check(row(0).contains(document.activeElement) && $("#inspector.hidden"), "Inspector did not return focus");
row(0).click();
await settle();
for (const q of [".canvas-pane", ".t-row", ".insp-controls", ".insp-tabs-wrap"]) {
  const el = $(q);
  check(el.clientWidth > 0 && el.scrollWidth <= el.clientWidth + 1, q+" is hidden or overflows");
}
check(Boolean($(".t-row .t-res-col").offsetWidth) === (width > 920), "Resource column visibility");
const initial = row(0);
const port = $("button[data-open-port]");
port.focus();
window.__deploydeckPatch({base:1, summary:{...mock.snapshot.summary, revision:2}, metrics:[[0,0.5,32,33]], rows:[]});
check(initial === row(0) && initial.querySelector(".t-res").textContent.includes("32.0 MB"),
      "Metrics refresh rebuilt the row or left stale memory usage");
check(document.activeElement === port && $("#overview-resources").textContent.includes("32.0 MB"),
      "Metrics refresh rebuilt inspector controls or left stale memory usage");
const fetched = calls("get_snapshot").length;
window.__deploydeckPatch({base:1, summary:{...mock.snapshot.summary, revision:2}, metrics:[], rows:[]});
check(calls("get_snapshot").length === fetched, "Repeated patch triggered a full fetch");
window.__deploydeckPatch({base:2, summary:{...mock.snapshot.summary, revision:3}, metrics:[],
    rows:[[1,{...mock.snapshot.deployments[1], name:"New Worker"}]],
    events:[{id:1,deployment_key:"reg:1",deployment_name:"New Worker",event_type:"started",
             created_at:"2026-01-01T00:00:00Z",message:"Started"}]});
check(row(1).textContent.includes("New Worker") && $("#cnt-events").textContent === "1" &&
      row(0).querySelector(".t-res").textContent.includes("32.0 MB"), "Partial row or event update failed");
window.__deploydeckSnapshot(mock.snapshot);
check(row(1).textContent.includes("New Worker"), "Stale snapshot replaced a newer patch");
mock.snapshot.summary.revision = 5;
mock.snapshot.deployments[0].memory_mb = 28;
window.__deploydeckPatch({base:4, summary:mock.snapshot.summary, metrics:[], rows:[]});
await settle();
check(calls("get_snapshot").length === fetched + 1 && $("#overview-resources").textContent.includes("28.0 MB"),
      "Missing patch failed to recover a fresh dashboard");
tab("health");
await settle();
check(!calls("inspect").length && !calls("read_logs").length, "Inspected before Logs or Env");
$("#health-url-input").value = "http://localhost:8000/draft";
$("#health-url-input").dispatchEvent(new Event("input"));
const updated = JSON.parse(JSON.stringify(mock.snapshot));
updated.deployments[0].health = {last_ok:true, last_latency_ms:12, recent:[]};
window.__deploydeckSnapshot(updated);
check($("#health-url-input").value.endsWith("/draft"), "Snapshot discarded the health URL draft");

tab("logs");
await settle();
check(mock.logs[0]?.key === "reg:0", "First log request missing");
for (const cmd of ["read_logs", "inspect"]) {
  const payload = calls(cmd).at(-1)?.payload;
  check(payload?.pid === 100 && payload.started_at === "first", cmd+" lost process identity");
}
row(1).click();
await settle();
check(mock.logs[1]?.key === "reg:1", "Second log request missing");
mock.logs[1].reply({content:"current", line_count:1});
await settle();
mock.logs[0].reply({content:"stale", line_count:1});
await settle();
check($("#log-console").textContent === "current", "Late logs replaced the current selection");
$("#log-console").focus();
check(!press("ArrowUp") && row(1).classList.contains("selected") && focused("#log-console"),
      "Log scrolling changed deployment selection");

tab("env");
await settle();
check(!calls("inspect").some(c => c.payload.reveal_secrets), "Secrets requested without consent");
$("#btn-reveal-secrets").click();
await settle();
check($(".env-val").textContent === "revealed-fixture", "Reveal failed");
row(0).click();
await settle();
check(!calls("inspect").at(-1).payload.reveal_secrets && !document.body.innerText.includes("revealed-fixture"),
      "Reveal persisted across selection");

$('[data-ia="pin"]').focus();
$('[data-ia="pin"]').click();
await settle();
check($("#f-interval").value === "77" && !$("#f-health-url").value, "Editor ignored saved health settings");
check(focused("#f-name") && $(".app").inert, "Editor failed to isolate keyboard focus");
$("#btn-save-reg").focus();
check(press("Tab") && focused("#btn-close-modal"), "Tab escaped the sheet");
check(press("Tab",{shiftKey:true}) && focused("#btn-save-reg"), "Shift-Tab escaped the sheet");
press("Escape");
check(focused('[data-ia="pin"]') && !$(".app").inert, "Closing editor lost focus");
$('[data-ia="pin"]').click();
await settle();
$("#btn-save-reg").click();
await settle();
const saved = calls("upsert_registry")[0]?.payload;
check(saved?.health_interval_secs === 77 && saved.health_url === null && saved.match_port === 9000 &&
      saved.match_cwd === null, "Saving an existing entry changed its settings");
$('[data-view="settings"]').click();
check($("#set-log-limit").getAttribute("aria-checked") === "false", "Log rotation was not opt-in");
$("#set-log-limit").click();
await settle();
check(calls("set_settings").at(-1).payload.limit_managed_logs === true &&
      $("#set-log-limit").getAttribute("aria-checked") === "true", "Log rotation preference");
for (const mode of ["dark", "light", "system"]) {
  $('[data-app="'+mode+'"]').focus();
  $('[data-app="'+mode+'"]').click();
  const expected = mode === "system" ? (matchMedia("(prefers-color-scheme: dark)").matches ? "dark" : "light") : mode;
  check(document.documentElement.dataset.appearance === expected &&
        calls("set_appearance").at(-1).payload.mode === mode &&
        focused('[data-app="'+mode+'"][aria-pressed="true"]'), "Appearance state or focus mismatch: "+mode);
}
window.__deploydeckMenu("updates");
check(focused("#software-update") && !$("#canvas-pane").scrollTop, "Update command failed to reveal Software Update");
check($("#update-current").textContent.includes("1.0.0") && $("#update-offer").hidden, "Missing current version");
$("#update-check").click();
$("#update-check").click();
check($("#update-check").disabled && calls("check_for_updates").length === 1, "Update checks overlapped");
const checked = {...mock.update, phase:"checked", checked_at:"2026-02-05T13:10:00Z"};
mock.finishCheck(checked);
await settle();
check(!$("#update-check").disabled && $("#update-status").textContent.includes("up to date"),
      "Manual check failed to report the current release");
const available = {...checked, available_version:"1.2.3", release_url:"https://example.invalid/releases/tag/v1.2.3"};
const currentSettings = $("#set-group");
currentSettings.focus();
window.__deploydeckUpdate({...available, method:"homebrew"});
check(currentSettings === document.activeElement && $("#update-notice").textContent.includes("v1.2.3"),
      "Background update changed focus or missed the notice");
check($("#update-notice").offsetHeight <= 16, "Update notice wrapped a short release number");
check(!$("#update-offer").hidden && $("#update-install").hidden && !$("#update-copy").hidden,
      "Homebrew build offered a direct replacement");
$("#update-copy").click();
await settle();
check(mock.copied === "brew upgrade --cask deploydeck", "Incorrect Homebrew command");
window.__deploydeckUpdate({...available, method:"manual"});
check($("#update-copy").hidden && $("#update-install").hidden && !$("#update-notes").hidden,
      "Unsupported location offered an automatic update");
$("#update-notes").click();
check(calls("open_url").at(-1).payload.url === available.release_url, "Incorrect release notes URL");
window.__deploydeckUpdate(available);
for (const q of ["#software-update", "#update-offer", '[data-view="settings"]']) {
  check($(q).scrollWidth <= $(q).clientWidth+1, "Update layout overflow in "+q);
}
$("#update-install").click();
check($("#confirmation").open && $("#confirm-title").textContent.includes("1.2.3"), "Install skipped version confirmation");
$('#confirmation [value="cancel"]').click();
await settle();
check(!calls("install_update").length, "Cancel still sent an update");
$("#update-install").click();
window.__deploydeckUpdate({...available, available_version:"1.2.4"});
$("#confirm-accept").click();
await settle();
check(!calls("install_update").length, "Confirmation installed a different release");
window.__deploydeckUpdate(available);
$("#update-install").click();
$("#confirm-accept").click();
await settle();
check(calls("install_update").length === 1 && calls("install_update")[0].payload.version === "1.2.3" &&
      $("#update-check").disabled && $("#update-install").disabled, "Installation did not lock the confirmed release");
window.__deploydeckUpdate({...available, phase:"error", error:"Checksum mismatch <fixture>"});
mock.failInstall("Could not install the update.");
await settle();
check($("#update-status").textContent.includes("<fixture>") && !$("#update-status").children.length &&
      !$("#update-check").disabled, "Update error was hidden or rendered as HTML");
window.__deploydeckUpdate(checked);
check($("#update-offer").hidden && !$("#update-notice").textContent, "Stale offer remained on screen");
window.__deploydeckSelect("reg:1");
check($(".nav-item.active").dataset.view === "active" && row(1).classList.contains("selected"),
      "Tray inspection left the app on Settings");
$('[data-ia="more"]').click();
$('[data-ctx="kill"]').click();
const replacement = JSON.parse(JSON.stringify(mock.snapshot));
// A PID may already have been reused by a new process.
replacement.deployments[1].started_at = "replacement";
window.__deploydeckSnapshot(replacement);
$("#confirm-accept").click();
await settle();
check(!calls("stop").length && !$("#confirmation").open, "Force Quit targeted a replacement process");
const preSuspend = calls("get_snapshot").length;
window.__deploydeckSuspend();
window.__deploydeckPatch({base:99, summary:{revision:100}});
check(calls("get_snapshot").length === preSuspend, "Hidden dashboard requested a recovery snapshot");
await window.__deploydeckResume("reg:0");
check(calls("get_snapshot").length === preSuspend+1 && row(0).classList.contains("selected"),
      "Resuming did not fetch current state and select the tray target");
const grouped = JSON.parse(JSON.stringify(mock.snapshot));
grouped.deployments = [0,1,2].map(i => ({...grouped.deployments[0], name:"Worker Pool", pinned:false, key:"worker:"+i}));
window.__deploydeckSnapshot(grouped);
$("#search-input").focus();
press("ArrowDown");
check(focused('[aria-expanded="false"]'), "Search did not reach a collapsed worker group");
press("ArrowRight");
check(focused('[aria-expanded="true"]') && $(".child-row"), "Keyboard could not expand workers");
press("ArrowDown");
check(focused(".child-row .t-main"), "Keyboard skipped the workers");
press("ArrowLeft");
press("ArrowLeft");
check(focused('[aria-expanded="false"]') && !$(".child-row"), "Keyboard could not collapse workers");
check(!mock.errors.length, mock.errors.join("; "));
return true;
"""#

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("UI smoke test failed: \(message)\n".utf8))
    exit(1)
}

final class Runner: NSObject, WKNavigationDelegate {
    var views = [WKWebView]()
    func run(width: Int, height: Int) {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        let menu = width == 920 ? "window.__initialMenu = 'updates';\n" : ""
        config.userContentController.addUserScript(WKUserScript(
            source: menu + fixture, injectionTime: .atDocumentStart, forMainFrameOnly: true))
        let view = WKWebView(frame: NSRect(x: 0, y: 0, width: width, height: height), configuration: config)
        views.append(view)
        view.navigationDelegate = self
        let url = URL(fileURLWithPath: "assets/index.html")
        view.loadFileURL(url, allowingReadAccessTo: url)
    }

    func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        fail(error.localizedDescription)
    }

    func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
        let width = Int(webView.frame.width)
        webView.callAsyncJavaScript(checks, arguments: ["width": width], in: nil, in: .page) { result in
            if case .failure(let error) = result { fail("\(width) pt: \(error as NSError)") }
            print("WebKit smoke test passed at \(width) pt")
            self.views.removeAll { $0 === webView }
            if self.views.isEmpty { exit(0) }
        }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
let runner = Runner()
runner.run(width: 1240, height: 820)
runner.run(width: 920, height: 600)
DispatchQueue.main.asyncAfter(deadline: .now() + 20) { fail("Timed out loading the app") }
app.run()
