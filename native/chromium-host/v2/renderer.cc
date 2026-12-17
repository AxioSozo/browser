// Renderer-side code of the v2 Chromium host, run by every helper process (renderer, GPU,
// network, ...; only renderers get these callbacks). It answers two questions the browser
// process cannot answer itself:
//   - "axio.origin?": the restore route's blank page reports its own serialised origin, so
//     location.replace runs only from an opaque origin (contract §15.5);
//   - focus changes: whether the focused element is editable or a password field, and its
//     bounds, for TEXT_INPUT (IME placement and secure input);
//   - the lifecycle rule's page-side reasons (contract §21.9): a hook in every document of
//     every frame (LifeHook below) reports what a freeze would cut off, and answers the
//     browser's "axio.life?" for the frame's current document (its proof that it runs).
// Everything it sends is untrusted in the browser process (a compromised renderer can lie
// about its own tab); host.cc validates types and bounds.
#include <functional>
#include <map>
#include <string>

#include "include/capi/cef_app_capi.h"
#include "include/capi/cef_dom_capi.h"
#include "include/capi/cef_render_process_handler_capi.h"
#include "include/capi/cef_v8_capi.h"
#include "include/capi/cef_values_capi.h"

#include "../core/cef_util.hpp"
#include "host.hpp"

namespace axio::v2 {

using cef::Ref;
using cef::view;

// ---- Renderer helper ----------------------------------------------------------------------
static Ref<cef_app_t> rendererAppRef;
static Ref<cef_render_process_handler_t> rendererHandler;

static void reply(cef_frame_t* frame, const char16_t* name, std::function<void(cef_list_value_t*)> fill) {
  std::u16string n = name;
  cef_string_t s = view(n);
  cef_process_message_t* message = cef::p_cef_process_message_create(&s);
  cef_list_value_t* args = message->get_argument_list(message);
  fill(args);
  args->base.release(&args->base);
  frame->send_process_message(frame, PID_BROWSER, message);
}

// ---- Lifecycle hook (contract §21.9) --------------------------------------------------------
// Installed from native code in every frame's main world as its context is created, before
// any of the page's scripts, so it is in every document of every frame, whatever the
// navigation (recheck 2, finding 1). It reports "<connections>,<waits>,<origin>":
//   connections  open or connecting WebSockets and EventSources, and peer connections that
//                are connecting, connected or disconnected, made with this document's
//                constructors (a frame's constructors are its own frame's: tracked there);
// (SharedWorker is not on the global yet when the context is made, so shared workers are
// tracked by the browser from DevTools target discovery instead.)
//   waits        Web Lock requests and IndexedDB opens or deletions of this document that are
//                not granted after 200 ms: another page of the origin may hold them (finding 3).
// The page cannot reach the report function (it lives in this closure), but it can change
// what the hook sees (replace a prototype's method, use another frame's constructor): that
// can only make its own tab look busier or idler; it is the page's own loss.
static const char16_t* LifeHook = uR"JS((function (R) {
'use strict';
const g = globalThis, Rf = Reflect, P = Proxy, S = Set, Pr = Promise, WR = WeakRef;
const qm = g.queueMicrotask.bind(g), st = g.setTimeout.bind(g), ct = g.clearTimeout.bind(g);
const origin = String(g.origin).slice(0, 400);
const ws = new S(), es = new S(), rtc = new S();
const LIVE = new S(['connecting', 'connected', 'disconnected']);
let waits = 0, last = null, queued = false, gone = false;
function state() {
  if (gone) return '0,0,' + origin;
  let rtcLive = 0;
  for (const s of ws) if (s.readyState >= 2) ws.delete(s);
  for (const s of es) if (s.readyState === 2) es.delete(s);
  for (const r of rtc) {  // weak: a peer connection the page dropped is not kept alive here
    const p = r.deref(), c = p && p.connectionState;
    if (!p || c === 'closed' || c === 'failed') rtc.delete(r); else if (LIVE.has(c)) rtcLive++;
  }
  return (ws.size + es.size + rtcLive) + ',' + waits + ',' + origin;
}
function push() {
  if (queued) return;
  queued = true;
  qm(() => { queued = false; const s = state(); if (s !== last) { last = s; R(s); } });
}
function track(name, keep, watch) {
  const C = g[name];
  if (typeof C !== 'function') return null;
  const W = new P(C, { construct(t, a, n) { const o = Rf.construct(t, a, n); keep(o); try { watch(o); } catch (e) {} push(); return o; } });
  try { g[name] = W; } catch (e) { return null; }
  return C;
}
function after(proto, name) {
  const f = proto && proto[name];
  if (typeof f === 'function') proto[name] = function () { try { return Rf.apply(f, this, arguments); } finally { push(); } };
}
track('WebSocket', (o) => ws.add(o), (o) => o.addEventListener('close', push));
const E = track('EventSource', (o) => es.add(o), (o) => o.addEventListener('error', push));
if (E) after(E.prototype, 'close');
const C = track('RTCPeerConnection', (o) => rtc.add(new WR(o)), (o) => o.addEventListener('connectionstatechange', push));
if (C) { after(C.prototype, 'close'); if (g.webkitRTCPeerConnection === C) g.webkitRTCPeerConnection = g.RTCPeerConnection; }
// A wait: pending after 200 ms until `end` (once).
function wait() {
  let on = false, done = false;
  const t = st(() => { if (!done) { on = true; waits++; push(); } }, 200);
  return () => { if (done) return; done = true; ct(t); if (on) { waits--; push(); } };
}
const L = g.LockManager && g.LockManager.prototype, request = L && L.request;
if (typeof request === 'function')
  L.request = function () {
    const a = Array.prototype.slice.call(arguments), i = a.length - 1, cb = a[i];
    if (i < 1 || typeof cb !== 'function') return Rf.apply(request, this, arguments);
    const end = wait();
    a[i] = function () { end(); return Rf.apply(cb, this, arguments); };
    const p = Rf.apply(request, this, a);
    Pr.prototype.then.call(p, end, end);
    return p;
  };
const F = g.IDBFactory && g.IDBFactory.prototype;
for (const name of ['open', 'deleteDatabase']) {
  const f = F && F[name];
  if (typeof f !== 'function') continue;
  F[name] = function () {
    const r = Rf.apply(f, this, arguments), end = wait();
    r.addEventListener('success', end); r.addEventListener('error', end);
    return r;
  };
}
// The answer to the browser's question, from a page task of its own: a timer, so in a hidden
// page it runs in the same wake-up as the page's timers already due, after them, and a socket
// one of them opens is in the answer (a freeze sent after it finds none due before the next
// wake-up). A page busy in a task answers late, and the browser takes no answer as "no".
state.answer = () => { st(() => R(state(), true), 1); };
g.addEventListener('pagehide', (e) => { if (e.persisted) { gone = true; push(); } });
g.addEventListener('pageshow', (e) => { if (e.persisted) { gone = false; push(); } });
push();
return state;
}))JS";

struct LifeHookEntry { cef_v8_context_t* context; cef_v8_value_t* state; int seq = 0; };
static std::map<std::string, LifeHookEntry> lifeHooks;  // frame identifier -> its current document's hook
static Ref<cef_v8_handler_t> lifeReport;

static std::string frameKey(cef_frame_t* f) { return cef::take(f->get_identifier(f)); }
static bool sameContext(cef_v8_context_t* a, cef_v8_context_t* b) {
  b->base.add_ref(&b->base);  // is_same takes a reference
  return a->is_same(a, b) != 0;
}
static void lifeDrop(const std::string& key) {
  auto it = lifeHooks.find(key);
  if (it == lifeHooks.end()) return;
  it->second.state->base.release(&it->second.state->base);
  it->second.context->base.release(&it->second.context->base);
  lifeHooks.erase(it);
}
static void lifeSend(cef_frame_t* f, int kind, int seq, bool hooked, const std::string& state) {
  reply(f, u"axio.life", [&](cef_list_value_t* list) {
    list->set_int(list, 0, kind);  // 0: a change; 1: the answer to "axio.life?" `seq`
    list->set_int(list, 1, seq);
    list->set_bool(list, 2, hooked);
    std::u16string v = json::toUtf16(state);
    cef_string_t vs = view(v);
    list->set_string(list, 3, &vs);
  });
}
static void lifeInstall(cef_frame_t* f, cef_v8_context_t* context) {
  std::string key = frameKey(f);
  // The main world only: CEF reports isolated worlds' contexts too, and the page's
  // constructors are the main world's.
  cef_v8_context_t* main = f->get_v8_context(f);
  bool isMain = main && sameContext(main, context);
  if (main) main->base.release(&main->base);
  if (!isMain) return;
  lifeDrop(key);
  if (!context->enter(context)) return;
  std::u16string code = LifeHook, url = u"axio-life";
  cef_string_t c = view(code), u = view(url);
  cef_v8_value_t* factory = nullptr;
  cef_v8_exception_t* exception = nullptr;
  if (context->eval(context, &c, &u, 0, &factory, &exception) && factory && factory->is_function(factory)) {
    std::u16string name = u"axioLife";
    cef_string_t n = view(name);
    cef_v8_value_t* report = cef::p_cef_v8_value_create_function(&n, lifeReport.retain());
    cef_v8_value_t* args[1] = {report};  // passed in: CEF takes the reference
    cef_v8_value_t* state = report ? factory->execute_function(factory, nullptr, 1, args) : nullptr;
    if (state && state->is_function(state)) {
      context->base.add_ref(&context->base);
      lifeHooks[key] = {context, state, 0};
    } else {
      if (state) state->base.release(&state->base);
      // Not hooked: the frame answers so (the browser never freezes it). Says why.
      std::string why = "no state";
      if (factory->has_exception(factory)) {
        cef_v8_exception_t* e = factory->get_exception(factory);
        if (e) { why = cef::take(e->get_message(e)) + " line " + std::to_string(e->get_line_number(e)); e->base.release(&e->base); }
        factory->clear_exception(factory);
      }
      lifeSend(f, 2, 0, false, why.substr(0, 400));
    }
  }
  if (factory) factory->base.release(&factory->base);
  if (exception) exception->base.release(&exception->base);
  context->exit(context);
}
// "axio.life?" for this frame: its current main-world document answers from a page task
// (`state.answer`, then lifeReport with kind 1); a document the hook does not run in answers
// "not hooked" at once.
static void lifeQuery(cef_frame_t* f, int seq) {
  cef_v8_context_t* context = f->get_v8_context(f);  // makes the main world if needed (and hooks it)
  bool asked = false;
  auto it = lifeHooks.find(frameKey(f));
  if (context && it != lifeHooks.end() && sameContext(it->second.context, context) && context->enter(context)) {
    std::u16string key = u"answer";
    cef_string_t k = view(key);
    cef_v8_value_t* fn = it->second.state;
    cef_v8_value_t* answer = fn->get_value_bykey(fn, &k);
    if (answer && answer->is_function(answer)) {
      it->second.seq = seq;
      cef_v8_value_t* v = answer->execute_function(answer, nullptr, 0, nullptr);
      asked = v != nullptr;
      if (v) v->base.release(&v->base);
    }
    if (answer) answer->base.release(&answer->base);
    context->exit(context);
  }
  if (context) context->base.release(&context->base);
  if (!asked) lifeSend(f, 1, seq, false, std::string());
}

cef_app_t* rendererApp() {
  rendererAppRef.api.get_render_process_handler = [](cef_app_t*) { return rendererHandler.retain(); };
  rendererHandler.api.on_process_message_received = [](cef_render_process_handler_t*, cef_browser_t* b, cef_frame_t* f,
                                                       cef_process_id_t source, cef_process_message_t* message) -> int {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(message);
    if (source != PID_BROWSER || !f) return 0;
    std::string name = cef::take(message->get_name(message));
    cef_list_value_t* args = message->get_argument_list(message);
    cef::Held heldArgs{args ? &args->base : nullptr};
    if (name == "axio.life?") {
      lifeQuery(f, args && args->get_size(args) == 1 && args->get_type(args, 0) == VTYPE_INT ? args->get_int(args, 0) : 0);
      return 1;
    }
    if (name != "axio.origin?") return 0;
    int epoch = args && args->get_size(args) == 1 && args->get_type(args, 0) == VTYPE_INT ? args->get_int(args, 0) : 0;
    // The document's own serialised origin, read in the renderer that hosts it.
    std::string origin = "?";
    cef_v8_context_t* context = f->get_v8_context(f);
    if (context && context->enter(context)) {
      std::u16string code = u"self.origin", url = u"axio-origin";
      cef_string_t c = view(code), u = view(url);
      cef_v8_value_t* result = nullptr;
      cef_v8_exception_t* exception = nullptr;
      if (context->eval(context, &c, &u, 0, &result, &exception) && result && result->is_string(result))
        origin = cef::take(result->get_string_value(result));
      if (result) result->base.release(&result->base);
      if (exception) exception->base.release(&exception->base);
      context->exit(context);
    }
    if (context) context->base.release(&context->base);
    reply(f, u"axio.origin", [&](cef_list_value_t* list) {
      list->set_int(list, 0, epoch);
      std::u16string o = json::toUtf16(origin);
      cef_string_t os = view(o);
      list->set_string(list, 1, &os);
    });
    return 1;
  };
  lifeReport.api.execute = [](cef_v8_handler_t*, const cef_string_t*, cef_v8_value_t* object, size_t count,
                              cef_v8_value_t* const* arguments, cef_v8_value_t**, cef_string_t*) -> int {
    AXIO_HOLD(object);
    std::string state;
    bool answer = count >= 2;  // (state, true): the answer to the frame's last question
    for (size_t i = 0; i < count; ++i) {
      cef_v8_value_t* a = arguments[i];
      if (i == 0 && a && a->is_string(a)) state = cef::take(a->get_string_value(a));
      if (a) a->base.release(&a->base);
    }
    cef_v8_context_t* context = cef::p_cef_v8_context_get_current_context();
    cef_frame_t* f = context ? context->get_frame(context) : nullptr;
    int seq = 0;
    if (f && answer) {
      auto it = lifeHooks.find(frameKey(f));
      if (it == lifeHooks.end() || !sameContext(it->second.context, context)) f = (f->base.release(&f->base), nullptr);
      else seq = it->second.seq;
    }
    if (f && !state.empty() && state.size() <= 512) lifeSend(f, answer ? 1 : 0, seq, true, state);
    if (f) f->base.release(&f->base);
    if (context) context->base.release(&context->base);
    return 1;
  };
  rendererHandler.api.on_context_created = [](cef_render_process_handler_t*, cef_browser_t* b, cef_frame_t* f,
                                              cef_v8_context_t* context) {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(context);
    if (f && context) lifeInstall(f, context);
  };
  rendererHandler.api.on_context_released = [](cef_render_process_handler_t*, cef_browser_t* b, cef_frame_t* f,
                                               cef_v8_context_t* context) {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(context);
    if (!f || !context) return;
    std::string key = frameKey(f);
    auto it = lifeHooks.find(key);
    if (it != lifeHooks.end() && sameContext(it->second.context, context)) lifeDrop(key);
  };
  rendererHandler.api.on_focused_node_changed = [](cef_render_process_handler_t*, cef_browser_t* b, cef_frame_t* f,
                                                   cef_domnode_t* node) {
    AXIO_HOLD(b); AXIO_HOLD(f); AXIO_HOLD(node);
    if (!f || !f->is_main(f)) return;
    bool editable = node && node->is_editable(node);
    bool password = editable && node->is_form_control_element(node) &&
                    node->get_form_control_element_type(node) == DOM_FORM_CONTROL_TYPE_INPUT_PASSWORD;
    cef_rect_t r = editable ? node->get_element_bounds(node) : cef_rect_t{};
    reply(f, u"axio.focus", [&](cef_list_value_t* list) {
      list->set_bool(list, 0, editable);
      list->set_bool(list, 1, password);
      list->set_int(list, 2, r.x);
      list->set_int(list, 3, r.y);
      list->set_int(list, 4, r.width);
      list->set_int(list, 5, r.height);
    });
  };
  return &rendererAppRef.api;
}

}  // namespace axio::v2
