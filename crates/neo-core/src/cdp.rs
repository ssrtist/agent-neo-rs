use crate::drivers::DriverError;
use crate::edge;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

pub const OFFSCREEN_POS: (i64, i64) = (-32000, -32000);
pub const WINDOW_SIZE: (i64, i64) = (1280, 900);

fn shared_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed creating tokio runtime for CDP")
    })
}

struct RpcRequest {
    method: String,
    params: Value,
    reply: oneshot::Sender<Result<Value, String>>,
}

pub struct CdpSession {
    tx: mpsc::UnboundedSender<RpcRequest>,
    next_id: AtomicI64,
}

impl CdpSession {
    pub fn connect(ws_url: &str) -> Result<Self, DriverError> {
        let rt = shared_runtime();
        let url = ws_url.to_string();
        let (ws_stream, _) = rt
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(12), tokio_tungstenite::connect_async(&url)).await
            })
            .map_err(|_| DriverError::Message(format!("CDP WebSocket connect timed out: {ws_url}")))?
            .map_err(|e| DriverError::Message(format!("CDP WebSocket connect failed ({ws_url}): {e}")))?;

        let (mut write, mut read) = ws_stream.split();
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<RpcRequest>();

        rt.spawn(async move {
            let mut pending: HashMap<i64, oneshot::Sender<Result<Value, String>>> = HashMap::new();
            let mut seq: i64 = 1;

            loop {
                tokio::select! {
                    maybe_req = req_rx.recv() => {
                        match maybe_req {
                            None => break,
                            Some(req) => {
                                let id = seq;
                                seq += 1;
                                pending.insert(id, req.reply);
                                let payload = json!({
                                    "id": id,
                                    "method": req.method,
                                    "params": req.params,
                                });
                                if write.send(Message::Text(payload.to_string())).await.is_err() {
                                    if let Some(ch) = pending.remove(&id) {
                                        let _ = ch.send(Err("CDP socket write closed".to_string()));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    maybe_msg = read.next() => {
                        match maybe_msg {
                            Some(Ok(Message::Text(txt))) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    if let Some(id) = v.get("id").and_then(|x| x.as_i64()) {
                                        if let Some(ch) = pending.remove(&id) {
                                            if let Some(err) = v.get("error") {
                                                let msg = err.get("message").and_then(|m| m.as_str()).unwrap_or("CDP error");
                                                let _ = ch.send(Err(msg.to_string()));
                                            } else {
                                                let _ = ch.send(Ok(v.get("result").cloned().unwrap_or(Value::Null)));
                                            }
                                        }
                                    }
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            Some(Ok(_)) => {}
                            Some(Err(_)) => break,
                        }
                    }
                }
            }

            for (_, ch) in pending.drain() {
                let _ = ch.send(Err("CDP connection closed".to_string()));
            }
        });

        Ok(Self {
            tx: req_tx,
            next_id: AtomicI64::new(1),
        })
    }

    pub fn call(&self, method: &str, params: Value, timeout_secs: f64) -> Result<Value, DriverError> {
        let _ = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(RpcRequest {
                method: method.to_string(),
                params,
                reply: reply_tx,
            })
            .map_err(|_| DriverError::Message("CDP session closed".to_string()))?;

        let rt = shared_runtime();
        let res = rt
            .block_on(async move {
                tokio::time::timeout(Duration::from_secs_f64(timeout_secs.max(0.5)), reply_rx).await
            })
            .map_err(|_| DriverError::Message(format!("CDP {method} timed out")))?
            .map_err(|_| DriverError::Message(format!("CDP {method} channel dropped")))?;

        res.map_err(DriverError::Message)
    }
}

pub struct CdpBrowser {
    pub port: u16,
    pub session: Arc<CdpSession>,
}

impl CdpBrowser {
    pub fn connect(port: u16) -> Result<Self, DriverError> {
        let ver = edge::cdp_version(port, 2.0)
            .ok_or_else(|| DriverError::Message(format!("no CDP browser listening on port {port}")))?;
        let ws = ver
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DriverError::Message("missing webSocketDebuggerUrl in /json/version".to_string()))?;
        let session = Arc::new(CdpSession::connect(ws)?);
        Ok(Self { port, session })
    }

    pub fn set_window_bounds(&self, target_id: &str, onscreen: bool) -> Result<(), DriverError> {
        let res = self.session.call(
            "Browser.getWindowForTarget",
            json!({ "targetId": target_id }),
            5.0,
        )?;
        let Some(window_id) = res.get("windowId").and_then(|v| v.as_i64()) else {
            return Ok(());
        };
        let _ = self.session.call(
            "Browser.setWindowBounds",
            json!({ "windowId": window_id, "bounds": { "windowState": "normal" } }),
            5.0,
        );
        let bounds = if onscreen {
            json!({ "left": 100, "top": 100, "width": WINDOW_SIZE.0, "height": WINDOW_SIZE.1 })
        } else {
            json!({ "left": OFFSCREEN_POS.0, "top": OFFSCREEN_POS.1, "width": WINDOW_SIZE.0, "height": WINDOW_SIZE.1 })
        };
        let _ = self.session.call(
            "Browser.setWindowBounds",
            json!({ "windowId": window_id, "bounds": bounds }),
            5.0,
        );
        Ok(())
    }

    pub fn create_target(&self, url: &str, new_window: bool, background: bool) -> Result<String, DriverError> {
        let res = self.session.call(
            "Target.createTarget",
            json!({
                "url": url,
                "newWindow": new_window,
                "background": background,
            }),
            10.0,
        )?;
        res.get("targetId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| DriverError::Message("Target.createTarget missing targetId".to_string()))
    }

    pub fn close_target(&self, target_id: &str) {
        let _ = self
            .session
            .call("Target.closeTarget", json!({ "targetId": target_id }), 3.0);
    }

    pub fn close_browser(&self) {
        let _ = self.session.call("Browser.close", json!({}), 3.0);
    }
}

/// JS helper injected inline inside Runtime.evaluate calls so `:visible` and `:has-text("...")`
/// Playwright-style selectors work identically inside Edge CDP.
const SELECTOR_HELPER_JS: &str = r#"
function __neoQueryAll(selStr) {
  function splitComma(s) {
    const out = [];
    let cur = '', q = null, paren = 0;
    for (let i = 0; i < s.length; i++) {
      const ch = s[i];
      if (q) { cur += ch; if (ch === q && s[i-1] !== '\\') q = null; continue; }
      if (ch === '"' || ch === "'") { q = ch; cur += ch; continue; }
      if (ch === '(') { paren++; cur += ch; continue; }
      if (ch === ')') { if (paren > 0) paren--; cur += ch; continue; }
      if (ch === ',' && paren === 0) { out.push(cur.trim()); cur = ''; continue; }
      cur += ch;
    }
    if (cur.trim()) out.push(cur.trim());
    return out;
  }
  function isVisible(el) {
    if (!el || !el.isConnected) return false;
    const style = window.getComputedStyle(el);
    if (!style || style.display === 'none' || style.visibility === 'hidden' || style.opacity === '0') return false;
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0;
  }
  const results = [];
  const seen = new Set();
  for (let part of splitComma(selStr)) {
    let wantVisible = false;
    if (part.includes(':visible')) {
      wantVisible = true;
      part = part.replace(/:visible/g, '').trim() || '*';
    }
    let hasText = null;
    const ht = part.match(/:has-text\((["'])(.*?)\1\)/i);
    if (ht) {
      hasText = ht[2].toLowerCase();
      part = part.replace(ht[0], '').trim() || '*';
    }
    try {
      const els = document.querySelectorAll(part);
      for (const el of els) {
        if (wantVisible && !isVisible(el)) continue;
        if (hasText !== null && !(el.innerText || el.textContent || '').toLowerCase().includes(hasText)) continue;
        if (!seen.has(el)) { seen.add(el); results.push(el); }
      }
    } catch (e) {}
  }
  return results;
}
function __neoIsVisible(el) {
  if (!el || !el.isConnected) return false;
  const style = window.getComputedStyle(el);
  if (!style || style.display === 'none' || style.visibility === 'hidden') return false;
  const r = el.getBoundingClientRect();
  return r.width > 0 && r.height > 0;
}
"#;

pub struct CdpPage {
    pub target_id: String,
    pub port: u16,
    session: CdpSession,
}

impl CdpPage {
    pub fn connect_by_target_id(port: u16, target_id: &str) -> Result<Self, DriverError> {
        let targets = edge::cdp_targets(port, 2.0);
        let found = targets
            .into_iter()
            .find(|t| t.get("id").and_then(|v| v.as_str()) == Some(target_id))
            .ok_or_else(|| DriverError::Message(format!("CDP target {target_id} not found")))?;
        let ws = found
            .get("webSocketDebuggerUrl")
            .and_then(|v| v.as_str())
            .ok_or_else(|| DriverError::Message("target missing webSocketDebuggerUrl".to_string()))?;
        let session = CdpSession::connect(ws)?;
        let _ = session.call("Page.enable", json!({}), 5.0);
        let _ = session.call("Runtime.enable", json!({}), 5.0);
        Ok(Self {
            target_id: target_id.to_string(),
            port,
            session,
        })
    }

    pub fn eval_json(&self, expression: &str) -> Result<Value, DriverError> {
        let res = self.session.call(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": false,
            }),
            10.0,
        )?;
        if res.get("exceptionDetails").is_some() {
            return Ok(Value::Null);
        }
        Ok(res
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    pub fn url(&self) -> String {
        if let Ok(Value::String(s)) = self.eval_json("window.location.href") {
            let t = s.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        // Fallback to Chromium /json/list target metadata (survives mid-navigation context destruction)
        for t in edge::cdp_targets(self.port, 1.0) {
            if t.get("id").and_then(|v| v.as_str()) == Some(self.target_id.as_str()) {
                if let Some(u) = t.get("url").and_then(|v| v.as_str()) {
                    return u.to_string();
                }
            }
        }
        String::new()
    }

    pub fn goto(&self, url: &str) -> Result<(), DriverError> {
        let _ = self.session.call("Page.navigate", json!({ "url": url }), 15.0)?;
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if let Ok(Value::String(rs)) = self.eval_json("document.readyState") {
                if rs == "interactive" || rs == "complete" {
                    return Ok(());
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(())
    }

    pub fn bring_to_front(&self) {
        let _ = self.session.call("Page.bringToFront", json!({}), 3.0);
    }

    pub fn clear_all_cookies(&self) {
        let _ = self.session.call("Network.enable", json!({}), 3.0);
        let _ = self.session.call("Network.clearBrowserCookies", json!({}), 5.0);
    }

    pub fn clear_domain_cookies(&self, domains: &[&str]) {
        let _ = self.session.call("Network.enable", json!({}), 3.0);
        let Ok(res) = self.session.call("Network.getAllCookies", json!({}), 5.0) else {
            return;
        };
        let Some(cookies) = res.get("cookies").and_then(|v| v.as_array()) else {
            return;
        };
        for c in cookies {
            let dom = c
                .get("domain")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim_start_matches('.')
                .to_lowercase();
            let matches = domains
                .iter()
                .any(|d| dom == *d || dom.ends_with(&format!(".{d}")));
            if matches {
                let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let raw_dom = c.get("domain").and_then(|v| v.as_str()).unwrap_or("");
                let path = c.get("path").and_then(|v| v.as_str()).unwrap_or("/");
                let _ = self.session.call(
                    "Network.deleteCookies",
                    json!({ "name": name, "domain": raw_dom, "path": path }),
                    2.0,
                );
            }
        }
    }

    pub fn find_first_visible(&self, selectors: &[&str]) -> Option<String> {
        let list_json = serde_json::to_string(selectors).ok()?;
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const sels = {list_json}; for (const s of sels) {{ const els = __neoQueryAll(s); for (const el of els) {{ if (__neoIsVisible(el)) return s; }} }} return null; }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
    }

    pub fn count_matches(&self, selectors: &[&str]) -> (usize, Option<String>) {
        let Ok(list_json) = serde_json::to_string(selectors) else {
            return (0, None);
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const sels = {list_json}; for (const s of sels) {{ const els = __neoQueryAll(s); if (els.length > 0) return {{ count: els.length, sel: s }}; }} return {{ count: 0, sel: null }}; }})()"
        );
        let Ok(val) = self.eval_json(&js) else {
            return (0, None);
        };
        let count = val.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let sel = val.get("sel").and_then(|v| v.as_str()).map(str::to_string);
        (count, sel)
    }

    pub fn combined_count(&self, combined_selector: &str) -> usize {
        let Ok(sel_json) = serde_json::to_string(combined_selector) else {
            return 0;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} return __neoQueryAll({sel_json}).length; }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize
    }

    pub fn nth_text(&self, selector: &str, idx_from_start: usize) -> String {
        let Ok(sel_json) = serde_json::to_string(selector) else {
            return String::new();
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const els = __neoQueryAll({sel_json}); const el = els[{idx_from_start}]; return el ? (el.innerText || el.textContent || '').trim() : ''; }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    pub fn last_text(&self, selector: &str) -> String {
        let Ok(sel_json) = serde_json::to_string(selector) else {
            return String::new();
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const els = __neoQueryAll({sel_json}); const el = els[els.length - 1]; return el ? (el.innerText || el.textContent || '').trim() : ''; }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    pub fn last_has_child(&self, bubble_selector: &str, child_selectors: &[&str]) -> bool {
        let Ok(bs_json) = serde_json::to_string(bubble_selector) else {
            return false;
        };
        let Ok(cs_json) = serde_json::to_string(child_selectors) else {
            return false;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const els = __neoQueryAll({bs_json}); const el = els[els.length - 1]; if (!el) return false; const cs = {cs_json}; for (const c of cs) {{ try {{ const f = el.querySelector(c); if (f && __neoIsVisible(f)) return true; }} catch(e) {{}} }} return false; }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }

    pub fn eval_on_last_bubble(&self, bubble_selector: &str, fn_body: &str) -> Value {
        let Ok(bs_json) = serde_json::to_string(bubble_selector) else {
            return Value::Null;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const els = __neoQueryAll({bs_json}); const node = els[els.length - 1]; if (!node) return null; return ({fn_body})(node); }})()"
        );
        self.eval_json(&js).unwrap_or(Value::Null)
    }

    pub fn is_disabled(&self, selector: &str) -> bool {
        let Ok(sel_json) = serde_json::to_string(selector) else {
            return true;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const el = __neoQueryAll({sel_json}).find(__neoIsVisible); if (!el) return true; return !!(el.disabled || el.getAttribute('aria-disabled') === 'true'); }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true)
    }

    pub fn click_selector(&self, selectors: &[&str]) -> bool {
        let Ok(list_json) = serde_json::to_string(selectors) else {
            return false;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const sels = {list_json}; for (const s of sels) {{ const el = __neoQueryAll(s).find(__neoIsVisible); if (el && !el.disabled && el.getAttribute('aria-disabled') !== 'true') {{ el.scrollIntoView({{block:'center', inline:'center'}}); const r = el.getBoundingClientRect(); return {{ ok: true, x: r.left + r.width / 2, y: r.top + r.height / 2 }}; }} }} return {{ ok: false }}; }})()"
        );
        let Ok(val) = self.eval_json(&js) else {
            return false;
        };
        if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return false;
        }
        let x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        self.mouse_click(x, y);
        true
    }

    pub fn click_any_visible(&self, selectors: &[&str]) -> bool {
        let Ok(list_json) = serde_json::to_string(selectors) else {
            return false;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const sels = {list_json}; for (const s of sels) {{ const el = __neoQueryAll(s).find(__neoIsVisible); if (el) {{ el.scrollIntoView({{block:'center', inline:'center'}}); const r = el.getBoundingClientRect(); return {{ ok: true, x: r.left + r.width / 2, y: r.top + r.height / 2 }}; }} }} return {{ ok: false }}; }})()"
        );
        let Ok(val) = self.eval_json(&js) else {
            return false;
        };
        if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return false;
        }
        let x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        self.mouse_click(x, y);
        true
    }

    fn mouse_click(&self, x: f64, y: f64) {
        let _ = self.session.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseMoved", "x": x, "y": y }),
            2.0,
        );
        let _ = self.session.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            2.0,
        );
        let _ = self.session.call(
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1 }),
            2.0,
        );
    }

    pub fn input_text_value(&self, selector: &str) -> String {
        let Ok(sel_json) = serde_json::to_string(selector) else {
            return String::new();
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const el = __neoQueryAll({sel_json}).find(__neoIsVisible); if (!el) return ''; if (typeof el.value === 'string') return el.value.trim(); return (el.innerText || el.textContent || '').trim(); }})()"
        );
        self.eval_json(&js)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    }

    pub fn focus_and_clear(&self, selector: &str) -> bool {
        let Ok(sel_json) = serde_json::to_string(selector) else {
            return false;
        };
        let js = format!(
            "(() => {{ {SELECTOR_HELPER_JS} const el = __neoQueryAll({sel_json}).find(__neoIsVisible); if (!el) return {{ ok: false }}; el.scrollIntoView({{block:'center'}}); el.focus(); const r = el.getBoundingClientRect(); return {{ ok: true, x: r.left + r.width / 2, y: r.top + r.height / 2 }}; }})()"
        );
        let Ok(val) = self.eval_json(&js) else {
            return false;
        };
        if val.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return false;
        }
        let x = val.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = val.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        self.mouse_click(x, y);
        std::thread::sleep(Duration::from_millis(80));
        self.select_all_and_delete();
        true
    }

    pub fn select_all_and_delete(&self) {
        // Ctrl+A
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyDown", "modifiers": 2, "windowsVirtualKeyCode": 65, "key": "a", "code": "KeyA" }),
            2.0,
        );
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyUp", "modifiers": 2, "windowsVirtualKeyCode": 65, "key": "a", "code": "KeyA" }),
            2.0,
        );
        // Backspace
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyDown", "windowsVirtualKeyCode": 8, "key": "Backspace", "code": "Backspace" }),
            2.0,
        );
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyUp", "windowsVirtualKeyCode": 8, "key": "Backspace", "code": "Backspace" }),
            2.0,
        );
    }

    pub fn insert_text(&self, text: &str) -> Result<(), DriverError> {
        // Insert via Input.insertText; for editors requiring a keystroke event (e.g. Quill), dispatch synthetic input too
        if text.chars().count() > 1 {
            let last_char = text.chars().last().unwrap();
            let prefix_len = text.len() - last_char.len_utf8();
            let prefix = &text[..prefix_len];
            self.session
                .call("Input.insertText", json!({ "text": prefix }), 10.0)?;
            let last_s = last_char.to_string();
            let _ = self.session.call(
                "Input.dispatchKeyEvent",
                json!({ "type": "keyDown", "text": last_s, "key": last_s }),
                5.0,
            );
            let _ = self.session.call(
                "Input.dispatchKeyEvent",
                json!({ "type": "char", "text": last_s, "key": last_s }),
                5.0,
            );
            let _ = self.session.call(
                "Input.dispatchKeyEvent",
                json!({ "type": "keyUp", "key": last_s }),
                5.0,
            );
        } else {
            self.session
                .call("Input.insertText", json!({ "text": text }), 10.0)?;
        }
        Ok(())
    }

    pub fn press_enter(&self) {
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "rawKeyDown", "windowsVirtualKeyCode": 13, "key": "Enter", "code": "Enter" }),
            2.0,
        );
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "char", "windowsVirtualKeyCode": 13, "text": "\r", "key": "Enter" }),
            2.0,
        );
        let _ = self.session.call(
            "Input.dispatchKeyEvent",
            json!({ "type": "keyUp", "windowsVirtualKeyCode": 13, "key": "Enter", "code": "Enter" }),
            2.0,
        );
    }
}
