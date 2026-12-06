export interface FetchHeader {
  name: string;
  value: string;
}

export type FetchError =
  | "dns"
  | "connect"
  | "tls"
  | "timeout"
  | "limit"
  | "queue-full"
  | "cancelled";

export interface FetchRequest {
  id: bigint;
  owner: bigint;
  method: string;
  url: string;
  headers: FetchHeader[];
  body?: Uint8Array;
  timeoutMs?: bigint;
  maxBodyBytes: bigint;
}

export interface FetchResponse {
  status: number;
  http2: boolean;
  headers: FetchHeader[];
  body: Uint8Array;
}

export type FetchOutcome =
  | { tag: "ok"; val: FetchResponse }
  | { tag: "err"; val: FetchError };

export type PromptKind = "alert" | "confirm" | "prompt";

export type PromptOutcome =
  | { tag: "accepted"; val: string | undefined }
  | { tag: "dismissed" };

export interface PromptRequest {
  frame: bigint;
  kind: PromptKind;
  message: string;
  defaultValue?: string;
}

export type PromptHandler = (prompt: PromptRequest) => PromptOutcome;

export interface WitCookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  expires?: bigint;
  hostOnly: boolean;
  secure: boolean;
  httpOnly: boolean;
  sameSite: string;
  partitionKey?: string;
}

export interface WitStorageEntry {
  key: string;
  value: string;
}

export interface WitOriginStorage {
  origin: string;
  entries: WitStorageEntry[];
}

export interface WitStorageState {
  cookies: WitCookie[];
  localStorage: WitOriginStorage[];
  indexedDb: WitOriginStorage[];
}

export type WitHistoryEntry =
  | { tag: "remote"; val: string }
  | { tag: "local"; val: [string, string] };

export interface WitTabState {
  url: string;
  history: WitHistoryEntry[];
  historyIndex: number;
  sessionStorage: WitOriginStorage[];
}

export type RawHistoryHandling = "push" | "replace";

export type RawGotoOutcome = "cross-document" | "fragment";

export type ConsoleLevel =
  | "log"
  | "debug"
  | "info"
  | "warning"
  | "error"
  | "assert"
  | "trace"
  | "dir"
  | "table"
  | "start-group"
  | "start-group-collapsed"
  | "end-group";

export interface ScriptException {
  text: string;
  filename: string;
  line: number;
  column: number;
}

export interface NavigationStart {
  url: string;
  replace: boolean;
  pending: boolean;
}

export type FrameEventType =
  | { tag: "navigated"; val: string }
  | { tag: "navigation-started"; val: NavigationStart }
  | { tag: "history-updated"; val: [string, string | undefined, RawHistoryHandling] }
  | { tag: "history-traversal"; val: number }
  | { tag: "frame-added"; val: string }
  | { tag: "frame-removed" }
  | { tag: "load" }
  | { tag: "document-opened" }
  | { tag: "timer"; val: bigint }
  | { tag: "fetch"; val: number }
  | { tag: "fetch-failed" }
  | { tag: "script-failed" }
  | { tag: "dom-content-loaded" }
  | { tag: "load-stopped" }
  | { tag: "console"; val: [ConsoleLevel, string] }
  | { tag: "exception-thrown"; val: ScriptException }
  | { tag: "binding"; val: [string, string] }
  | { tag: "window-opened"; val: bigint }
  | { tag: "navigation-failed"; val: string };

export interface FrameEvent {
  frame: bigint;
  event: FrameEventType;
}

export interface FrameInfo {
  id: bigint;
  parent?: bigint;
  url: string;
}

export interface ContentSize {
  width: number;
  height: number;
}

export interface DomRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface ScreenshotClip {
  x: number;
  y: number;
  width: number;
  height: number;
}

export type WitScreenshotFormat =
  | { tag: "png" }
  | { tag: "jpeg"; val: number };

export interface RawScreenshotRequest {
  frame: bigint;
  width: number;
  height: number;
  clip?: ScreenshotClip;
  format: WitScreenshotFormat;
  omitBackground: boolean;
}

export type ScreenshotFormat =
  | { tag: "png" }
  | { tag: "jpeg"; quality?: number };

export interface ScreenshotRequest {
  frame?: bigint | number;
  width: number;
  height: number;
  clip?: ScreenshotClip;
  format?: ScreenshotFormat;
  omitBackground?: boolean;
}

export interface NodeHandle {
  frame: bigint;
  node: bigint;
  documentGeneration: bigint;
}

export type DomError =
  | { tag: "stale" }
  | { tag: "missing" }
  | { tag: "failed"; val: string };

export class DomNodeError extends Error {
  readonly code: "stale" | "missing" | "failed";
  readonly reason: string | undefined;

  constructor(payload: DomError) {
    const reason = payload.tag === "failed" ? payload.val : undefined;
    super(
      payload.tag === "stale"
        ? "node handle is stale"
        : payload.tag === "missing"
          ? "node is missing"
          : `node lookup failed: ${payload.val}`,
    );
    this.name = "DomNodeError";
    this.code = payload.tag;
    this.reason = reason;
  }
}

export type AxPropertyValue =
  | { tag: "flag"; val: boolean }
  | { tag: "integer"; val: bigint }
  | { tag: "number"; val: number }
  | { tag: "text"; val: string }
  | { tag: "nodes"; val: BigUint64Array };

export interface AxProperty {
  name: string;
  value: AxPropertyValue;
}

export interface AxNode {
  handle: NodeHandle;
  ignored: boolean;
  role: string;
  name?: string;
  description?: string;
  value?: string;
  properties: AxProperty[];
  parent?: NodeHandle;
  children: NodeHandle[];
}

export interface AxTree {
  root?: NodeHandle;
  nodes: AxNode[];
  truncated: boolean;
  mutationEpoch: bigint;
}

export interface AxTreeOptions {
  root?: NodeHandle;
  includeIgnored: boolean;
  includeText: boolean;
  maxNodes: number;
  includeFrames: boolean;
}

export interface NodeState {
  nodeType: number;
  tagName: string;
  namespace: string;
  connected: boolean;
  inShadowTree: boolean;
  hasShadowRoot: boolean;
  visible: boolean;
  enabled: boolean;
  editable: boolean;
  focusable: boolean;
  focused: boolean;
  value?: string;
  checked?: boolean;
  indeterminate?: boolean;
  selected?: boolean;
  invalid: boolean;
}

export interface PointerEventPayload {
  x: number;
  y: number;
  button: number;
  modifiers?: number;
}

export interface WheelEventPayload {
  x: number;
  y: number;
  deltaX: number;
  deltaY: number;
  modifiers?: number;
}

export interface KeyEventPayload {
  key: string;
  modifiers?: number;
}

export type KeyInput = KeyEventPayload | string;

export type InputEvent =
  | { tag: "pointer-move"; val: PointerEventPayload }
  | { tag: "pointer-down"; val: PointerEventPayload }
  | { tag: "pointer-up"; val: PointerEventPayload }
  | { tag: "double-click"; val: PointerEventPayload }
  | { tag: "touch-start"; val: PointerEventPayload }
  | { tag: "touch-move"; val: PointerEventPayload }
  | { tag: "touch-end"; val: PointerEventPayload }
  | { tag: "touch-cancel"; val: PointerEventPayload }
  | { tag: "wheel"; val: WheelEventPayload }
  | { tag: "key-down"; val: KeyInput }
  | { tag: "key-up"; val: KeyInput }
  | { tag: "insert-text"; val: string };

export interface RawPointerEvent {
  x: number;
  y: number;
  button: number;
  modifiers: number;
}

export interface RawWheelEvent {
  x: number;
  y: number;
  deltaX: number;
  deltaY: number;
  modifiers: number;
}

export interface RawKeyEvent {
  key: string;
  modifiers: number;
}

export type RawInputEvent =
  | { tag: "pointer-move"; val: RawPointerEvent }
  | { tag: "pointer-down"; val: RawPointerEvent }
  | { tag: "pointer-up"; val: RawPointerEvent }
  | { tag: "double-click"; val: RawPointerEvent }
  | { tag: "touch-start"; val: RawPointerEvent }
  | { tag: "touch-move"; val: RawPointerEvent }
  | { tag: "touch-end"; val: RawPointerEvent }
  | { tag: "touch-cancel"; val: RawPointerEvent }
  | { tag: "wheel"; val: RawWheelEvent }
  | { tag: "key-down"; val: RawKeyEvent }
  | { tag: "key-up"; val: RawKeyEvent }
  | { tag: "insert-text"; val: string };

export interface UploadFile {
  name: string;
  data: Uint8Array;
  mimeType: string;
  lastModified: bigint;
}

export interface RenderedFrame {
  width: number;
  height: number;
  rgba: Uint8Array;
}

export interface RawOpenedTab {
  id: bigint;
  opener?: bigint;
  tab: RawTab;
}

export interface RawContext extends Partial<Disposable> {
  userAgent(): string;
  openTab(url: string, html: string): RawTab;
  cookies(): WitCookie[];
  setCookie(url: string, header: string): boolean;
  clearCookies(): void;
  localStorage(origin: string): WitStorageEntry[];
  clearLocalStorage(origin: string): void;
  exportStorageState(): WitStorageState;
  importStorageState(state: WitStorageState): void;
  addInitScript(script: string): bigint;
  removeInitScript(id: bigint): void;
  clearCache(): void;
  setCacheDisabled(disabled: boolean): void;
  takeOpenedTabs(): RawOpenedTab[];
  takeClosedTabs(): BigUint64Array;
}

export interface RawTab extends Partial<Disposable> {
  mount(url: string, html: string): void;
  goto(url: string): RawGotoOutcome;
  back(): boolean;
  forward(): boolean;
  reload(): void;
  canGoBack(): boolean;
  canGoForward(): boolean;
  owner(): bigint;
  url(): string;
  lastResponse(): NavigationResponse | undefined;
  addInitScript(script: string): bigint;
  removeInitScript(id: bigint): void;
  addBinding(name: string): void;
  eval(source: string): string;
  evalBounded(source: string, timeoutMs: bigint): string;
  evalIn(frame: bigint, source: string): string;
  evalBoundedIn(frame: bigint, source: string, timeoutMs: bigint): string;
  frames(): FrameInfo[];
  contentSize(frame: bigint): ContentSize;
  documentGeneration(frame: bigint): bigint;
  axTree(options: AxTreeOptions | undefined): AxTree;
  axNode(node: NodeHandle): AxNode;
  nodeBox(node: NodeHandle): DomRect | undefined;
  nodeQuads(node: NodeHandle): DomRect[];
  nodeState(node: NodeHandle): NodeState;
  nodeAttributes(node: NodeHandle): Array<[string, string]>;
  scrollIntoView(node: NodeHandle): void;
  focusNode(node: NodeHandle): NodeHandle | undefined;
  hitTest(x: number, y: number): NodeHandle | undefined;
  querySelector(root: NodeHandle | undefined, selector: string): NodeHandle | undefined;
  querySelectorAll(root: NodeHandle | undefined, selector: string): NodeHandle[];
  setFileInput(selector: string, files: UploadFile[], append: boolean): void;
  setExtraHeaders(headers: FetchHeader[]): void;
  setBlockedUrls(patterns: string[]): void;
  stopLoading(): void;
  screenshot(request: RawScreenshotRequest): Uint8Array;
  dispatchInput(event: RawInputEvent): void;
  setUserAgent(value?: string): void;
  userAgent(): string;
  setViewport(width: number, height: number): void;
  setDeviceScaleFactor(value: number): void;
  deviceScaleFactor(): number;
  render(width: number, height: number): RenderedFrame;
  step(): bigint | undefined;
  events(): FrameEvent[];
  title(): string;
  text(): string;
  sessionStorage(origin: string): WitStorageEntry[];
  clearSessionStorage(origin: string): void;
  exportTabState(): WitTabState;
  importTabState(state: WitTabState): void;
  windowId(): bigint | undefined;
  windowOpener(): bigint | undefined;
  isClosed(): boolean;
}

export interface RawContextConstructor {
  new (userAgent?: string, timeZone?: string): RawContext;
}

export interface RawTabConstructor {
  new (url: string, html: string): RawTab;
}

export interface RawCdpSession extends Partial<Disposable> {
  handleMessage(text: string): void;
  takeOutbound(): string[];
  nextDeadline(): bigint | undefined;
  step(): bigint | undefined;
}

export interface RawCdpSessionConstructor {
  new (targetTab?: bigint): RawCdpSession;
}

export interface RawWebDriverHttpReply {
  status: number;
  body: string;
}

export type RawWebDriverClassicResult =
  | { tag: "immediate"; val: RawWebDriverHttpReply }
  | { tag: "pending"; val: bigint };

export type RawWebDriverOutbound =
  | { tag: "http"; val: [bigint, number, string] }
  | { tag: "bidi"; val: [bigint, string] }
  | { tag: "bidi-close"; val: bigint };

export interface RawWebDriverCore extends Partial<Disposable> {
  handleClassic(
    method: string,
    path: string,
    body: string,
  ): RawWebDriverClassicResult;
  hasSession(sessionId: string): boolean;
  openBidi(sessionId?: string): bigint;
  closeBidi(connectionId: bigint): void;
  handleBidi(connectionId: bigint, text: string): void;
  takeOutbound(): RawWebDriverOutbound[];
  shutdownRequested(): boolean;
  nextDeadline(): bigint | undefined;
  step(): bigint | undefined;
}

export interface RawWebDriverCoreConstructor {
  new (wsBaseUrl?: string): RawWebDriverCore;
}

export interface WebDriverClassicReply {
  tag: "immediate";
  status: number;
  body: string;
}

export interface WebDriverClassicPending {
  tag: "pending";
  id: bigint;
}

export type WebDriverClassicResult =
  | WebDriverClassicReply
  | WebDriverClassicPending;

export interface EngineProtocol {
  CdpSession: RawCdpSessionConstructor;
  WebdriverCore: RawWebDriverCoreConstructor;
  step(): bigint | undefined;
  cdpVersion(wsHost: string): string;
  cdpList(wsHost: string): string;
  cdpProtocol(): string;
}

export type WebDriverCoreOutbound =
  | { tag: "http"; requestId: bigint; status: number; body: string }
  | { tag: "bidi"; connectionId: bigint; text: string }
  | { tag: "bidi-close"; connectionId: bigint };

export interface RawEngine {
  Context: RawContextConstructor;
  Tab?: RawTabConstructor;
  CdpSession?: RawCdpSessionConstructor;
  WebdriverCore?: RawWebDriverCoreConstructor;
  registerFont(data: Uint8Array): number;
  completeFetch(id: bigint, outcome: FetchOutcome): boolean;
  step?: () => bigint | undefined;
  cdpVersion?: (wsHost: string) => string;
  cdpList?: (wsHost: string) => string;
  cdpProtocol?: () => string;
}

export interface EngineExports {
  engine: RawEngine;
  _util?: {
    stop?: () => void;
    whenIdle?: () => Promise<void>;
  };
}

export type CoreModuleLoader = (
  path: string,
) => WebAssembly.Module | Promise<WebAssembly.Module>;

export type Instantiate = (
  getCoreModule: CoreModuleLoader,
  imports: any,
) => EngineExports | Promise<EngineExports>;

export type SameSitePolicy = "Strict" | "Lax" | "None";

export interface StorageCookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  expires: number;
  httpOnly: boolean;
  secure: boolean;
  sameSite: SameSitePolicy;
  hostOnly?: boolean;
  sameSiteRaw?: "Default";
  partitionKey?: string;
}

export interface StorageEntry {
  key: string;
  value: string;
}

export interface StorageOriginEntry {
  name: string;
  value: string;
}

export interface StorageOrigin {
  origin: string;
  localStorage: StorageOriginEntry[];
}

export interface IndexedDbOrigin {
  origin: string;
  entries: StorageEntry[];
}

export interface StorageState {
  cookies: StorageCookie[];
  origins: StorageOrigin[];
  indexedDB?: IndexedDbOrigin[];
}

export type HistoryEntry =
  | { tag: "remote"; val: string }
  | { tag: "local"; val: [string, string] };

export interface TabSessionStorageOrigin {
  origin: string;
  entries: StorageEntry[];
}

export interface TabState {
  url: string;
  history: HistoryEntry[];
  historyIndex: number;
  sessionStorage: TabSessionStorageOrigin[];
}

export type WaitUntil = "load" | "domcontentloaded" | "networkidle" | "quiet";

export type NavigationReason =
  | "load"
  | "domcontentloaded"
  | "networkidle"
  | "quiet"
  | "fragment"
  | "timeout"
  | "aborted"
  | "step-cap"
  | "navigation-failed";

export interface NavigationResponse {
  url: string;
  status: number;
  headers: FetchHeader[];
}

export interface NavigationResult {
  ok: boolean;
  reason: NavigationReason;
  url: string;
  steps: number;
  idleSteps: number;
  elapsedMs: number;
  error?: string;
  status?: number;
  headers?: FetchHeader[];
}

export interface StepResult {
  delayMs: number | null;
  events: FrameEvent[];
  inFlight: number;
  url: string;
  settled: boolean;
}

export interface BudgetOptions {
  timeoutMs?: number;
  maxSteps?: number;
  maxIdleSteps?: number;
  signal?: AbortSignal;
}

export class StateConversionError extends TypeError {
  readonly path: string;

  constructor(path: string, message: string) {
    super(`${path}: ${message}`);
    this.name = "StateConversionError";
    this.path = path;
  }
}

export class BrowserDisposedError extends Error {
  constructor(what: string) {
    super(`${what} is disposed`);
    this.name = "BrowserDisposedError";
  }
}
