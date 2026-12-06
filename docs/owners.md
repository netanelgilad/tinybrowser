# Concept owners

Where each domain concept is parsed, validated, and decided. A second copy is a
bug: the fix deletes it and adds a guard to `tools/check` when a grep can see
it (#239).

| Concept | Owner | Other layers take |
| --- | --- | --- |
| CSS viewport and device scale factor | `renderer::protocol::Viewport` (`crates/dom/src/protocol.rs`) | the type and `DeviceScaleFactor`; never a second DPR |
| Browsing-context names | `renderer::protocol::ContextName` | `Option<ContextName>`; `""` is not a name |
| Target names and keywords | `renderer::protocol::TargetName` | the type; never a `_self`/`_blank` spelling |
| Serialized origins | `net::SerializedOrigin` | `Origin`/`Site` after parsing |
| Origin to URL | `net::origin_url` (`crates/net/src/lib.rs`) | the `Url`, not a string |
| URL parse with a document encoding | `js::url_parts::encoding_parse_url` | the encoding label, never a second percent-encode loop |
| WebIDL buffer source byte copies | `js::bindings::buffer_source_copy` (`crates/renderer/src/js/bindings/webidl.rs`) | the copied `Vec<u8>`; never `TypedArray::to_vec`
| Site for an origin | `net::site_for_origin`, `cookies::site_for_origin` | the site string |
| Referrer policy | `net::referrer` | the enum |
| Header grammar and request methods | `net::protocol`, `net::cors` | `http`/`net` types |
| Sandbox flags | `net::SandboxFlags` | the bit set |
| Fetch vocabulary, CSP & SRI | `net::fetch`, `net::csp` | `DialRequest`, `DialOutcome`, `RedirectGate`, `integrity_verifies` (`dial` never depends on `renderer`/`dom`) |
| Enumerated attributes | `enumerated!` (`crates/enumerated`) | generated `parse`/`Deserialize` |
| Secure context | `net::secure_context` | the computed bit |
| Wall/monotonic time | `net::Clock`/`ClockSource` | an injected clock (`NetworkHost::clock()`) |
| Task spawning and timers for manager and automation code | `crates/rt` | `spawn`, `JoinHandle`, `sleep`/`sleep_until`/`timeout`; `run_ready`/`next_deadline` drive the wasm executor |
| Timer queues | `crates/renderer/src/timers.rs` (`TimerQueue`) | schedule/cancel/drain against `runtime.now()` |
| Rendering opportunities and the "update the rendering" step | `crates/renderer/src/engine/rendering.rs` (`Engine::update_rendering`) | the per-document substeps in `crates/renderer/src/document/rendering.rs`; animation frame callbacks are `crates/renderer/src/js/animation_frames.rs`, never a JS timer |
| Parser-inserted script scheduling (`defer`, `async`) | `crates/renderer/src/document` (`parser::prepare`, `Document::run_parser_deferred_scripts`) | the script element's node id; never a second deferred list |
| Blocking network dials | `NetworkHost::dial_blocking` | one `start_dial` + timeout wait helper |
| Fetch policy | `net::Agent` with `net::Transport` | the transport only feeds bytes (#233) |
| HTTP cache | `crates/browser/src/network.rs` | the browser's response store |
| Owner-only profile and daemon runtime files | `browser::private_fs` (`crates/browser/src/private_fs.rs`) | create with mode 0700/0600 at creation; atomic replace via temp file and rename |
| Per-origin key/value rows and `blob:` object URLs | `crates/webstorage/src/lib.rs` (`StorageService`, `StorageAreas`, `SessionStorage`, `StorageKey`, `ObjectUrlStore`) | `StorageKind` plus authorized `StorageKey`, or `ObjectUrlStore` through `StorageHost` |
| IndexedDB databases and records | `crates/renderer/src/js/scripts/web/indexeddb.js` | the `indexeddb` area through the storage seam |
| Carrier dial adapter | `crates/dial` | one conversion from `DialRequest` to `net::Request`, plus the buffered body reader |
| Renderer session core | `crates/browser/src/renderer_session.rs` (`Session`, `HostClient`, `SyncServiceHost`) | the process child and the embedded carrier each drive one session; a carrier supplies the host transport, never a second engine loop |
| Wasm host contract | `crates/wasm/wit/browser.wit` | one `WireRequest` per `host.start-fetch`; policy stays in `net` |
| WPT timeout policy | `tools/wpt/timeouts.py` | flags from `cli.py` |
| WPT test selection | `tools/wpt-harness/src/suite.rs` (manifest) | — |
| WPT response metadata | `tools/wpt-harness/src/{services,wrapper,template}.rs` | — |
| WPT report, verdict, record, publish & website TS types | `tools/wpt-report` | `tools/wpt/results.py` delegates; `apps/website/src/lib/record-types.ts` generated |
