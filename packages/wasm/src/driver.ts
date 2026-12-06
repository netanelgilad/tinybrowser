import {
  cookieFromWit,
  decodeDomString,
  storageStateFromWit,
  storageStateToWit,
  tabStateFromWit,
  tabStateToWit,
} from "./state.js";
import { CdpAdapter, CdpSession } from "./cdp.js";
import { BrowserDisposedError, DomNodeError } from "./types.js";
import type {
  AxNode,
  AxTree,
  AxTreeOptions,
  BudgetOptions,
  ContentSize,
  CoreModuleLoader,
  DomError,
  DomRect,
  EngineExports,
  EngineProtocol,
  FetchHeader,
  FrameEvent,
  FrameInfo,
  InputEvent,
  Instantiate,
  KeyInput,
  NavigationReason,
  NavigationResponse,
  NavigationResult,
  NodeHandle,
  NodeState,
  PromptHandler,
  PromptKind,
  PromptOutcome,
  PromptRequest,
  RawContext,
  RawEngine,
  RawGotoOutcome,
  RawInputEvent,
  RawOpenedTab,
  RawPointerEvent,
  RawScreenshotRequest,
  RawTab,
  RenderedFrame,
  ScreenshotRequest,
  StepResult,
  StorageCookie,
  StorageEntry,
  StorageState,
  TabState,
  UploadFile,
  WaitUntil,
} from "./types.js";
import { WebDriverAdapter, WebDriverCore } from "./webdriver.js";
import { HostBridge } from "./transport.js";
import type { Transport } from "./transport.js";
import { createMinimalWasi } from "./wasi.js";
import type { WasiImports } from "./wasi.js";

export const HOST_INTERFACE = "tinybrowser:browser/host";

export const DEFAULT_NAVIGATION_BUDGET = {
  timeoutMs: 25_000,
  maxSteps: 10_000,
  maxIdleSteps: 400,
} as const;

const POST_MOUNT_SETTLE_MS = 350;
const PUMP_SLICE_MS = 250;
const MIN_LOAD_TICK_MS = 50;
const NETWORK_IDLE_MS = 500;

// https://tc39.es/ecma262/#sec-systemtimezoneidentifier
function hostTimeZone(): string {
  return Intl.DateTimeFormat().resolvedOptions().timeZone;
}

export interface TinyBrowserOptions {
  instantiate: Instantiate;
  module: CoreModuleLoader;
  transport: Transport;
  wasi?: WasiImports;
  fonts?: readonly Uint8Array[];
  loadFonts?: () => Promise<readonly Uint8Array[]>;
  onWake?: (owner: bigint) => void;
  onError?: (error: unknown) => void;
  onUserPrompt?: PromptHandler;
}

export interface CreateContextOptions {
  userAgent?: string;
  timeZone?: string;
  storageState?: StorageState;
  onUserPrompt?: PromptHandler;
}

export interface NavigationOptions extends BudgetOptions {
  waitUntil?: WaitUntil;
}

export interface IdleOptions extends BudgetOptions {
  waitUntil?: "networkidle" | "quiet";
}

export interface OpenedTab {
  id: bigint;
  opener?: bigint;
  tab: BrowserTab;
}

interface BrowserContextInit {
  raw: RawContext;
  bridge: HostBridge;
  wakeups: OwnerWakeups;
  router: PromptRouter;
  ensureFonts: () => Promise<void>;
  onDispose: () => void;
}

interface BrowserTabInit {
  raw: RawTab;
  context: BrowserContext;
  bridge: HostBridge;
  wakeups: OwnerWakeups;
  router: PromptRouter;
  ensureFonts: () => Promise<void>;
  onDispose: () => void;
}

interface PromptScope {
  tab?: BrowserTab;
  context?: BrowserContext;
}

class PromptRouter {
  readonly #global: PromptHandler | undefined;
  #active: PromptScope | undefined;

  constructor(handler: PromptHandler | undefined) {
    this.#global = handler;
  }

  run<T>(scope: PromptScope, operation: () => T): T {
    const previous = this.#active;
    this.#active = scope;
    try {
      return operation();
    } finally {
      this.#active = previous;
    }
  }

  handle(
    frame: bigint,
    kind: PromptKind,
    message: string,
    defaultValue: string | undefined,
  ): PromptOutcome {
    const scope = this.#active;
    const handler =
      scope?.tab?.promptHandler ??
      scope?.context?.promptHandler ??
      this.#global;
    if (handler === undefined) return { tag: "dismissed" };
    const prompt: PromptRequest = {
      frame,
      kind,
      message,
      ...(defaultValue === undefined ? {} : { defaultValue }),
    };
    return handler(prompt);
  }
}

function frameId(frame: bigint | number | undefined): bigint {
  if (frame === undefined) return 0n;
  if (typeof frame === "bigint") {
    if (frame < 0n || frame > 18_446_744_073_709_551_615n) {
      throw new RangeError("frame must be an unsigned 64-bit integer");
    }
    return frame;
  }
  if (!Number.isSafeInteger(frame) || frame < 0) {
    throw new RangeError("frame must be a non-negative safe integer");
  }
  return BigInt(frame);
}

function modifiers(value: number | undefined): number {
  const resolved = value ?? 0;
  if (!Number.isInteger(resolved) || resolved < 0 || resolved > 255) {
    throw new RangeError("modifiers must be an unsigned 8-bit integer");
  }
  return resolved;
}

function rawPointerEvent(payload: {
  x: number;
  y: number;
  button: number;
  modifiers?: number;
}): RawPointerEvent {
  return {
    x: payload.x,
    y: payload.y,
    button: payload.button,
    modifiers: modifiers(payload.modifiers),
  };
}

function rawInputEvent(event: InputEvent): RawInputEvent {
  switch (event.tag) {
    case "pointer-move":
      return { tag: "pointer-move", val: rawPointerEvent(event.val) };
    case "pointer-down":
      return { tag: "pointer-down", val: rawPointerEvent(event.val) };
    case "pointer-up":
      return { tag: "pointer-up", val: rawPointerEvent(event.val) };
    case "double-click":
      return { tag: "double-click", val: rawPointerEvent(event.val) };
    case "touch-start":
      return { tag: "touch-start", val: rawPointerEvent(event.val) };
    case "touch-move":
      return { tag: "touch-move", val: rawPointerEvent(event.val) };
    case "touch-end":
      return { tag: "touch-end", val: rawPointerEvent(event.val) };
    case "touch-cancel":
      return { tag: "touch-cancel", val: rawPointerEvent(event.val) };
    case "wheel":
      return {
        tag: "wheel",
        val: {
          x: event.val.x,
          y: event.val.y,
          deltaX: event.val.deltaX,
          deltaY: event.val.deltaY,
          modifiers: modifiers(event.val.modifiers),
        },
      };
    case "key-down":
      return { tag: "key-down", val: rawKeyEvent(event.val) };
    case "key-up":
      return { tag: "key-up", val: rawKeyEvent(event.val) };
    case "insert-text":
      return { tag: "insert-text", val: event.val };
    default: {
      const exhaustive: never = event;
      return exhaustive;
    }
  }
}

function rawKeyEvent(value: KeyInput): { key: string; modifiers: number } {
  if (typeof value === "string") return { key: value, modifiers: 0 };
  return { key: value.key, modifiers: modifiers(value.modifiers) };
}

function domErrorPayload(error: unknown): DomError | undefined {
  if (!(error instanceof Error)) return undefined;
  const payload: unknown = Reflect.get(error, "payload");
  if (typeof payload !== "object" || payload === null) return undefined;
  switch (Reflect.get(payload, "tag")) {
    case "stale":
      return { tag: "stale" };
    case "missing":
      return { tag: "missing" };
    case "failed": {
      const reason: unknown = Reflect.get(payload, "val");
      return typeof reason === "string" ? { tag: "failed", val: reason } : undefined;
    }
    default:
      return undefined;
  }
}

function withDomErrors<T>(operation: () => T): T {
  try {
    return operation();
  } catch (error) {
    const payload = domErrorPayload(error);
    if (payload === undefined) throw error;
    throw new DomNodeError(payload);
  }
}

function rawAxTreeOptions(
  options: Partial<AxTreeOptions> | undefined,
): AxTreeOptions | undefined {
  if (options === undefined) return undefined;
  return {
    ...(options.root === undefined ? {} : { root: options.root }),
    includeIgnored: options.includeIgnored ?? true,
    includeText: options.includeText ?? true,
    maxNodes: options.maxNodes ?? 0,
    includeFrames: options.includeFrames ?? false,
  };
}

function rawScreenshotRequest(
  request: ScreenshotRequest,
): RawScreenshotRequest {
  const format = request.format ?? { tag: "png" };
  let rawFormat: RawScreenshotRequest["format"];
  if (format.tag === "png") {
    rawFormat = { tag: "png" };
  } else {
    const quality = format.quality ?? 90;
    if (!Number.isInteger(quality) || quality < 0 || quality > 100) {
      throw new RangeError("screenshot jpeg quality must be an integer 0-100");
    }
    rawFormat = { tag: "jpeg", val: quality };
  }
  return {
    frame: frameId(request.frame),
    width: dimension(request.width, "screenshot width"),
    height: dimension(request.height, "screenshot height"),
    ...(request.clip === undefined ? {} : { clip: request.clip }),
    format: rawFormat,
    omitBackground: request.omitBackground ?? false,
  };
}

class OwnerWakeups {
  readonly #waiters = new Map<bigint, Set<() => void>>();

  wake(owner: bigint): void {
    const waiters = this.#waiters.get(owner);
    if (waiters === undefined) return;
    this.#waiters.delete(owner);
    for (const resolve of waiters) resolve();
  }

  wait(
    owner: bigint,
    milliseconds: number,
    signal?: AbortSignal,
  ): Promise<void> {
    if (signal?.aborted === true) return Promise.resolve();
    return new Promise((resolve) => {
      let timer: ReturnType<typeof setTimeout> | undefined;
      let settled = false;
      const finish = (): void => {
        if (settled) return;
        settled = true;
        if (timer !== undefined) clearTimeout(timer);
        if (signal !== undefined) signal.removeEventListener("abort", finish);
        const waiters = this.#waiters.get(owner);
        if (waiters !== undefined) {
          waiters.delete(finish);
          if (waiters.size === 0) this.#waiters.delete(owner);
        }
        resolve();
      };

      timer = setTimeout(finish, milliseconds);
      let waiters = this.#waiters.get(owner);
      if (waiters === undefined) {
        waiters = new Set();
        this.#waiters.set(owner, waiters);
      }
      waiters.add(finish);
      if (signal !== undefined) {
        signal.addEventListener("abort", finish, { once: true });
        if (signal.aborted) finish();
      }
    });
  }
}

class WakeBus {
  readonly #listeners = new Set<() => void>();

  listen(listener: () => void): () => void {
    this.#listeners.add(listener);
    return () => {
      this.#listeners.delete(listener);
    };
  }

  emit(): void {
    for (const listener of [...this.#listeners]) listener();
  }
}

function requireEngineProtocol(raw: RawEngine): EngineProtocol {
  const {
    CdpSession,
    WebdriverCore,
    step,
    cdpVersion,
    cdpList,
    cdpProtocol,
  } = raw;
  if (
    CdpSession === undefined ||
    WebdriverCore === undefined ||
    step === undefined ||
    cdpVersion === undefined ||
    cdpList === undefined ||
    cdpProtocol === undefined
  ) {
    throw new Error(
      "the WebAssembly engine does not expose the CDP and WebDriver protocol surface",
    );
  }
  return { CdpSession, WebdriverCore, step, cdpVersion, cdpList, cdpProtocol };
}

function nowMs(): number {
  return typeof performance === "undefined" ? Date.now() : performance.now();
}

function formatError(error: unknown): string {
  if (error instanceof Error) {
    const payload: unknown = Reflect.get(error, "payload");
    return payload === undefined
      ? error.message
      : `${error.message}: ${String(payload)}`;
  }
  return typeof error === "string" ? error : String(error);
}

function safeTabUrl(tab: RawTab): string {
  try {
    return tab.url();
  } catch {
    return "";
  }
}

function tabHasContent(tab: RawTab): boolean {
  try {
    return tab.text().trim().length > 0;
  } catch {
    return false;
  }
}

function budgetValue(
  value: number | undefined,
  fallback: number,
  name: string,
): number {
  if (value === undefined) return fallback;
  if (!Number.isSafeInteger(value) || value <= 0) {
    throw new RangeError(`${name} must be a positive safe integer`);
  }
  return value;
}

function dimension(value: number, name: string): number {
  if (!Number.isSafeInteger(value) || value <= 0 || value > 4_294_967_295) {
    throw new RangeError(`${name} must be a positive 32-bit integer`);
  }
  return value;
}

function deviceScaleFactor(value: number, name: string): number {
  if (!Number.isFinite(value) || value <= 0) {
    throw new RangeError(`${name} must be a positive finite number`);
  }
  return value;
}

export class TinyBrowser {
  readonly raw: RawEngine;
  readonly bridge: HostBridge;
  readonly #root: EngineExports;
  readonly #wakeups: OwnerWakeups;
  readonly #router: PromptRouter;
  readonly #wake: WakeBus;
  readonly #contexts = new Set<BrowserContext>();
  readonly #adapters = new Set<{ dispose(): void }>();
  readonly #loadFonts: (() => Promise<readonly Uint8Array[]>) | undefined;
  #fontsLoading: Promise<void> | undefined;
  #fontsLoaded = false;
  #fontFamilyCount = 0;
  #protocol: EngineProtocol | undefined;
  #disposed = false;

  constructor(
    root: EngineExports,
    bridge: HostBridge,
    wakeups: OwnerWakeups,
    router: PromptRouter,
    wake: WakeBus,
    options: TinyBrowserOptions,
  ) {
    this.#root = root;
    this.raw = root.engine;
    this.bridge = bridge;
    this.#wakeups = wakeups;
    this.#router = router;
    this.#wake = wake;
    this.#loadFonts = options.loadFonts;
    for (const font of options.fonts ?? []) {
      this.#fontFamilyCount += this.raw.registerFont(font);
    }
  }

  get fontFamilyCount(): number {
    return this.#fontFamilyCount;
  }

  createContext(options: CreateContextOptions = {}): BrowserContext {
    this.#assertLive();
    const witState =
      options.storageState === undefined
        ? undefined
        : storageStateToWit(options.storageState);
    const rawContext = new this.raw.Context(options.userAgent, options.timeZone ?? hostTimeZone());
    let context: BrowserContext;
    context = new BrowserContext({
      raw: rawContext,
      bridge: this.bridge,
      wakeups: this.#wakeups,
      router: this.#router,
      ensureFonts: () => this.#ensureLazyFonts(),
      onDispose: () => {
        this.#contexts.delete(context);
      },
    });
    if (options.onUserPrompt !== undefined) {
      context.setPromptHandler(options.onUserPrompt);
    }
    if (witState !== undefined) rawContext.importStorageState(witState);
    this.#contexts.add(context);
    return context;
  }

  registerFont(data: Uint8Array): number {
    this.#assertLive();
    const families = this.raw.registerFont(data);
    this.#fontFamilyCount += families;
    return families;
  }

  onWake(listener: () => void): () => void {
    this.#assertLive();
    return this.#wake.listen(listener);
  }

  step(): bigint | null {
    this.#assertLive();
    return this.#protocolSurface().step() ?? null;
  }

  cdpVersion(webSocketHost: string): string {
    this.#assertLive();
    return this.#protocolSurface().cdpVersion(webSocketHost);
  }

  cdpList(webSocketHost: string): string {
    this.#assertLive();
    return this.#protocolSurface().cdpList(webSocketHost);
  }

  cdpProtocol(): string {
    this.#assertLive();
    return this.#protocolSurface().cdpProtocol();
  }

  openCdpSession(targetTab?: bigint): CdpSession {
    this.#assertLive();
    const Cdp = this.#protocolSurface().CdpSession;
    return new CdpSession(new Cdp(targetTab));
  }

  openWebDriver(wsBaseUrl?: string): WebDriverCore {
    this.#assertLive();
    const WebdriverCore = this.#protocolSurface().WebdriverCore;
    return new WebDriverCore(new WebdriverCore(wsBaseUrl));
  }

  createCdpAdapter(): CdpAdapter {
    this.#assertLive();
    const adapter = new CdpAdapter({
      engine: this.#protocolSurface(),
      onWake: (listener) => this.onWake(listener),
    });
    this.#adapters.add(adapter);
    return adapter;
  }

  createWebDriverAdapter(wsBaseUrl?: string): WebDriverAdapter {
    this.#assertLive();
    const WebdriverCore = this.#protocolSurface().WebdriverCore;
    const adapter = new WebDriverAdapter(
      new WebdriverCore(wsBaseUrl),
      { onWake: (listener) => this.onWake(listener) },
    );
    this.#adapters.add(adapter);
    return adapter;
  }

  isDisposed(): boolean {
    return this.#disposed;
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    for (const adapter of [...this.#adapters]) adapter.dispose();
    this.#adapters.clear();
    this.bridge.cancelAll();
    for (const context of [...this.#contexts]) context.dispose();
    this.#contexts.clear();
    this.#root._util?.stop?.();
  }

  [Symbol.dispose](): void {
    this.dispose();
  }

  async #ensureLazyFonts(): Promise<void> {
    if (this.#fontsLoaded) return;
    if (this.#fontsLoading === undefined) {
      this.#fontsLoading = (async () => {
        if (this.#loadFonts !== undefined) {
          for (const font of await this.#loadFonts()) {
            this.registerFont(font);
          }
        }
        this.#fontsLoaded = true;
      })();
    }
    await this.#fontsLoading;
  }

  #assertLive(): void {
    if (this.#disposed) throw new BrowserDisposedError("TinyBrowser");
  }

  #protocolSurface(): EngineProtocol {
    this.#protocol ??= requireEngineProtocol(this.raw);
    return this.#protocol;
  }
}

export class BrowserContext {
  readonly raw: RawContext;
  readonly #bridge: HostBridge;
  readonly #wakeups: OwnerWakeups;
  readonly #router: PromptRouter;
  readonly #ensureFonts: () => Promise<void>;
  readonly #onDispose: () => void;
  readonly #tabs = new Set<BrowserTab>();
  #promptHandler: PromptHandler | undefined;
  #disposed = false;

  constructor(init: BrowserContextInit) {
    this.raw = init.raw;
    this.#bridge = init.bridge;
    this.#wakeups = init.wakeups;
    this.#router = init.router;
    this.#ensureFonts = init.ensureFonts;
    this.#onDispose = init.onDispose;
  }

  get promptHandler(): PromptHandler | undefined {
    return this.#promptHandler;
  }

  setPromptHandler(handler: PromptHandler | null): void {
    this.#assertLive();
    this.#promptHandler = handler ?? undefined;
  }

  userAgent(): string {
    this.#assertLive();
    return this.raw.userAgent();
  }

  openTab(url = "about:blank", html = ""): BrowserTab {
    this.#assertLive();
    const rawTab = this.#router.run({ context: this }, () =>
      this.raw.openTab(url, html),
    );
    return this.#wrapTab(rawTab);
  }

  takeOpenedTabs(): OpenedTab[] {
    this.#assertLive();
    return this.raw.takeOpenedTabs().map((entry) => this.#wrapOpenedTab(entry));
  }

  takeClosedTabs(): bigint[] {
    this.#assertLive();
    return Array.from(this.raw.takeClosedTabs());
  }

  cookies(): StorageCookie[] {
    this.#assertLive();
    return this.raw.cookies().map(cookieFromWit);
  }

  setCookie(url: string, header: string): boolean {
    this.#assertLive();
    return this.raw.setCookie(url, header);
  }

  clearCookies(): void {
    this.#assertLive();
    this.raw.clearCookies();
  }

  localStorage(origin: string): StorageEntry[] {
    this.#assertLive();
    return this.raw.localStorage(origin).map(({ key, value }) => ({
      key: decodeDomString(key),
      value: decodeDomString(value),
    }));
  }

  clearLocalStorage(origin: string): void {
    this.#assertLive();
    this.raw.clearLocalStorage(origin);
  }

  exportStorageState(): StorageState {
    this.#assertLive();
    return storageStateFromWit(this.raw.exportStorageState());
  }

  importStorageState(state: StorageState): void {
    this.#assertLive();
    this.raw.importStorageState(storageStateToWit(state));
  }

  addInitScript(script: string): bigint {
    this.#assertLive();
    return this.raw.addInitScript(script);
  }

  removeInitScript(id: bigint): void {
    this.#assertLive();
    this.raw.removeInitScript(id);
  }

  clearCache(): void {
    this.#assertLive();
    this.raw.clearCache();
  }

  setCacheDisabled(disabled: boolean): void {
    this.#assertLive();
    this.raw.setCacheDisabled(disabled);
  }

  isDisposed(): boolean {
    return this.#disposed;
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    for (const tab of [...this.#tabs]) tab.dispose();
    this.#tabs.clear();
    this.raw[Symbol.dispose]?.();
    this.#onDispose();
  }

  [Symbol.dispose](): void {
    this.dispose();
  }

  #wrapTab(rawTab: RawTab): BrowserTab {
    let tab: BrowserTab;
    tab = new BrowserTab({
      raw: rawTab,
      context: this,
      bridge: this.#bridge,
      wakeups: this.#wakeups,
      router: this.#router,
      ensureFonts: this.#ensureFonts,
      onDispose: () => {
        this.#tabs.delete(tab);
      },
    });
    this.#tabs.add(tab);
    return tab;
  }

  #wrapOpenedTab(entry: RawOpenedTab): OpenedTab {
    return {
      id: entry.id,
      ...(entry.opener === undefined ? {} : { opener: entry.opener }),
      tab: this.#wrapTab(entry.tab),
    };
  }

  #assertLive(): void {
    if (this.#disposed) throw new BrowserDisposedError("BrowserContext");
  }
}

export class BrowserTab {
  readonly raw: RawTab;
  readonly #context: BrowserContext;
  readonly #bridge: HostBridge;
  readonly #wakeups: OwnerWakeups;
  readonly #router: PromptRouter;
  readonly #ensureFonts: () => Promise<void>;
  readonly #onDispose: () => void;
  readonly #owner: bigint;
  #promptHandler: PromptHandler | undefined;
  #eventListener: ((event: FrameEvent) => void) | undefined;
  #disposed = false;

  constructor(init: BrowserTabInit) {
    this.raw = init.raw;
    this.#context = init.context;
    this.#bridge = init.bridge;
    this.#wakeups = init.wakeups;
    this.#router = init.router;
    this.#ensureFonts = init.ensureFonts;
    this.#onDispose = init.onDispose;
    this.#owner = init.raw.owner();
  }

  get promptHandler(): PromptHandler | undefined {
    return this.#promptHandler;
  }

  setPromptHandler(handler: PromptHandler | null): void {
    this.#assertLive();
    this.#promptHandler = handler ?? undefined;
  }

  setEventListener(listener: ((event: FrameEvent) => void) | null): void {
    this.#assertLive();
    this.#eventListener = listener ?? undefined;
  }

  owner(): bigint {
    this.#assertLive();
    return this.#owner;
  }

  url(): string {
    this.#assertLive();
    return this.raw.url();
  }

  title(): string {
    this.#assertLive();
    return this.raw.title();
  }

  text(): string {
    this.#assertLive();
    return this.raw.text();
  }

  userAgent(): string {
    this.#assertLive();
    return this.raw.userAgent();
  }

  setUserAgent(value?: string): void {
    this.#assertLive();
    this.raw.setUserAgent(value);
  }

  canGoBack(): boolean {
    this.#assertLive();
    return this.raw.canGoBack();
  }

  canGoForward(): boolean {
    this.#assertLive();
    return this.raw.canGoForward();
  }

  goto(url: string, options: NavigationOptions = {}): Promise<NavigationResult> {
    this.#assertLive();
    const startedAt = nowMs();
    let outcome: RawGotoOutcome;
    try {
      outcome = this.#run(() => {
        this.#deliverEvents(this.raw.events());
        return this.raw.goto(url);
      });
    } catch (error) {
      return Promise.resolve(
        this.#failureResult(startedAt, "navigation-failed", formatError(error)),
      );
    }
    if (outcome === "fragment") {
      return Promise.resolve(this.#fragmentResult(startedAt));
    }
    return this.#pump(true, options, "load", startedAt);
  }

  mount(
    url: string,
    html: string,
    options: NavigationOptions = {},
  ): Promise<NavigationResult> {
    this.#assertLive();
    const startedAt = nowMs();
    try {
      this.#run(() => {
        this.#deliverEvents(this.raw.events());
        this.raw.mount(url, html);
      });
    } catch (error) {
      return Promise.resolve(
        this.#failureResult(startedAt, "navigation-failed", formatError(error)),
      );
    }
    return this.#pump(true, options, "load", startedAt);
  }

  back(options: NavigationOptions = {}): Promise<NavigationResult> {
    this.#assertLive();
    const startedAt = nowMs();
    let moved: boolean;
    try {
      moved = this.#run(() => {
        this.#deliverEvents(this.raw.events());
        return this.raw.back();
      });
    } catch (error) {
      return Promise.resolve(
        this.#failureResult(startedAt, "navigation-failed", formatError(error)),
      );
    }
    if (!moved) {
      return Promise.resolve(
        this.#failureResult(
          startedAt,
          "navigation-failed",
          "no previous history entry",
        ),
      );
    }
    return this.#pump(true, options, "load", startedAt);
  }

  forward(options: NavigationOptions = {}): Promise<NavigationResult> {
    this.#assertLive();
    const startedAt = nowMs();
    let moved: boolean;
    try {
      moved = this.#run(() => {
        this.#deliverEvents(this.raw.events());
        return this.raw.forward();
      });
    } catch (error) {
      return Promise.resolve(
        this.#failureResult(startedAt, "navigation-failed", formatError(error)),
      );
    }
    if (!moved) {
      return Promise.resolve(
        this.#failureResult(
          startedAt,
          "navigation-failed",
          "no next history entry",
        ),
      );
    }
    return this.#pump(true, options, "load", startedAt);
  }

  waitForIdle(options: IdleOptions = {}): Promise<NavigationResult> {
    this.#assertLive();
    const startedAt = nowMs();
    return this.#pump(
      false,
      { ...options, waitUntil: options.waitUntil ?? "quiet" },
      "quiet",
      startedAt,
    );
  }

  step(): StepResult {
    this.#assertLive();
    const delay = this.#run(() => this.raw.step());
    const events = this.raw.events();
    this.#deliverEvents(events);
    const inFlight = this.#bridge.inFlightFor(this.#owner);
    const delayMs = delay === undefined ? null : Number(delay);
    return {
      delayMs,
      events,
      inFlight,
      url: safeTabUrl(this.raw),
      settled: delayMs === null && inFlight === 0,
    };
  }

  eval(source: string): string {
    this.#assertLive();
    return this.#run(() => this.raw.eval(source));
  }

  evalBounded(source: string, timeoutMs: number): string {
    this.#assertLive();
    const timeout = budgetValue(timeoutMs, 1, "evalBounded timeoutMs");
    return this.#run(() => this.raw.evalBounded(source, BigInt(timeout)));
  }

  evalIn(frame: bigint | number, source: string): string {
    this.#assertLive();
    return this.#run(() =>
      this.raw.evalIn(frameId(frame), source),
    );
  }

  evalBoundedIn(
    frame: bigint | number,
    source: string,
    timeoutMs?: number,
  ): string {
    this.#assertLive();
    const timeout = budgetValue(
      timeoutMs,
      DEFAULT_NAVIGATION_BUDGET.timeoutMs,
      "evalBoundedIn timeoutMs",
    );
    return this.#run(() =>
      this.raw.evalBoundedIn(frameId(frame), source, BigInt(timeout)),
    );
  }

  frames(): FrameInfo[] {
    this.#assertLive();
    return this.raw.frames();
  }

  contentSize(frame: bigint | number = 0n): ContentSize {
    this.#assertLive();
    return this.raw.contentSize(frameId(frame));
  }

  documentGeneration(frame: bigint | number = 0n): bigint {
    this.#assertLive();
    return this.raw.documentGeneration(frameId(frame));
  }

  axTree(options?: Partial<AxTreeOptions>): AxTree {
    this.#assertLive();
    return this.raw.axTree(rawAxTreeOptions(options));
  }

  axNode(node: NodeHandle): AxNode {
    this.#assertLive();
    return withDomErrors(() => this.raw.axNode(node));
  }

  nodeBox(node: NodeHandle): DomRect | null {
    this.#assertLive();
    return withDomErrors(() => this.raw.nodeBox(node)) ?? null;
  }

  nodeQuads(node: NodeHandle): DomRect[] {
    this.#assertLive();
    return withDomErrors(() => this.raw.nodeQuads(node));
  }

  nodeState(node: NodeHandle): NodeState {
    this.#assertLive();
    return withDomErrors(() => this.raw.nodeState(node));
  }

  nodeAttributes(node: NodeHandle): Array<[string, string]> {
    this.#assertLive();
    return withDomErrors(() => this.raw.nodeAttributes(node));
  }

  scrollIntoView(node: NodeHandle): void {
    this.#assertLive();
    withDomErrors(() => this.#run(() => this.raw.scrollIntoView(node)));
  }

  focusNode(node: NodeHandle): NodeHandle | null {
    this.#assertLive();
    return withDomErrors(() => this.#run(() => this.raw.focusNode(node))) ?? null;
  }

  hitTest(x: number, y: number): NodeHandle | null {
    this.#assertLive();
    return this.raw.hitTest(x, y) ?? null;
  }

  querySelector(selector: string, root?: NodeHandle): NodeHandle | null {
    this.#assertLive();
    return withDomErrors(() => this.raw.querySelector(root, selector)) ?? null;
  }

  querySelectorAll(selector: string, root?: NodeHandle): NodeHandle[] {
    this.#assertLive();
    return withDomErrors(() => this.raw.querySelectorAll(root, selector));
  }

  setFileInput(
    selector: string,
    files: UploadFile[],
    append = false,
  ): void {
    this.#assertLive();
    this.#run(() => this.raw.setFileInput(selector, files, append));
  }

  setExtraHeaders(headers: FetchHeader[]): void {
    this.#assertLive();
    this.raw.setExtraHeaders(headers);
  }

  setBlockedUrls(patterns: string[]): void {
    this.#assertLive();
    this.raw.setBlockedUrls(patterns);
  }

  stopLoading(): void {
    this.#assertLive();
    this.#run(() => this.raw.stopLoading());
  }

  async screenshot(request: ScreenshotRequest): Promise<Uint8Array> {
    this.#assertLive();
    const raw = rawScreenshotRequest(request);
    await this.#ensureFonts();
    this.#assertLive();
    return this.raw.screenshot(raw);
  }

  dispatchInput(event: InputEvent): void {
    this.#assertLive();
    this.#run(() => this.raw.dispatchInput(rawInputEvent(event)));
  }

  windowId(): bigint | null {
    this.#assertLive();
    return this.raw.windowId() ?? null;
  }

  windowOpener(): bigint | null {
    this.#assertLive();
    return this.raw.windowOpener() ?? null;
  }

  isClosed(): boolean {
    if (this.#disposed) return true;
    return this.raw.isClosed();
  }

  setViewport(width: number, height: number): void {
    this.#assertLive();
    this.raw.setViewport(
      dimension(width, "setViewport width"),
      dimension(height, "setViewport height"),
    );
  }

  setDeviceScaleFactor(value: number): void {
    this.#assertLive();
    this.raw.setDeviceScaleFactor(
      deviceScaleFactor(value, "setDeviceScaleFactor value"),
    );
  }

  deviceScaleFactor(): number {
    this.#assertLive();
    return this.raw.deviceScaleFactor();
  }

  async render(width: number, height: number): Promise<RenderedFrame> {
    this.#assertLive();
    const renderWidth = dimension(width, "render width");
    const renderHeight = dimension(height, "render height");
    await this.#ensureFonts();
    this.#assertLive();
    return this.raw.render(renderWidth, renderHeight);
  }

  sessionStorage(origin: string): StorageEntry[] {
    this.#assertLive();
    return this.raw.sessionStorage(origin).map(({ key, value }) => ({
      key: decodeDomString(key),
      value: decodeDomString(value),
    }));
  }

  exportTabState(): TabState {
    this.#assertLive();
    return tabStateFromWit(this.raw.exportTabState());
  }

  importTabState(state: TabState): void {
    this.#assertLive();
    this.raw.importTabState(tabStateToWit(state));
  }

  lastResponse(): NavigationResponse | null {
    this.#assertLive();
    const response = this.raw.lastResponse();
    if (response === undefined) return null;
    return {
      url: response.url,
      status: response.status,
      headers: response.headers.map((header) => ({ ...header })),
    };
  }

  addInitScript(script: string): bigint {
    this.#assertLive();
    return this.raw.addInitScript(script);
  }

  removeInitScript(id: bigint): void {
    this.#assertLive();
    this.raw.removeInitScript(id);
  }

  addBinding(name: string): void {
    this.#assertLive();
    this.raw.addBinding(name);
  }

  waitForWake(delayMs: number, signal?: AbortSignal): Promise<void> {
    this.#assertLive();
    return this.#wakeups.wait(this.#owner, delayMs, signal);
  }

  reload(options: NavigationOptions = {}): Promise<NavigationResult> {
    this.#assertLive();
    return this.#reload(options, "load");
  }

  restoreTabState(
    state: TabState,
    options: NavigationOptions = {},
  ): Promise<NavigationResult> {
    this.#assertLive();
    this.importTabState(state);
    return this.#reload(options, "quiet");
  }

  #reload(
    options: NavigationOptions,
    defaultWaitUntil: WaitUntil,
  ): Promise<NavigationResult> {
    const startedAt = nowMs();
    try {
      this.#run(() => {
        this.#deliverEvents(this.raw.events());
        this.raw.reload();
      });
    } catch (error) {
      return Promise.resolve(
        this.#failureResult(startedAt, "navigation-failed", formatError(error)),
      );
    }
    return this.#pump(true, options, defaultWaitUntil, startedAt);
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    this.#bridge.cancelOwner(this.#owner);
    this.raw[Symbol.dispose]?.();
    this.#onDispose();
  }

  isDisposed(): boolean {
    return this.#disposed;
  }

  [Symbol.dispose](): void {
    this.dispose();
  }

  #failureResult(
    startedAt: number,
    reason: NavigationReason,
    error: string,
  ): NavigationResult {
    return {
      ok: false,
      reason,
      url: safeTabUrl(this.raw),
      steps: 0,
      idleSteps: 0,
      elapsedMs: Math.round(nowMs() - startedAt),
      error,
    };
  }

  #fragmentResult(startedAt: number): NavigationResult {
    return {
      ok: true,
      reason: "fragment",
      url: safeTabUrl(this.raw),
      steps: 0,
      idleSteps: 0,
      elapsedMs: Math.round(nowMs() - startedAt),
    };
  }

  async #pump(
    freshNavigation: boolean,
    options: NavigationOptions,
    defaultWaitUntil: WaitUntil,
    startedAt: number,
  ): Promise<NavigationResult> {
    const timeoutMs = budgetValue(
      options.timeoutMs,
      DEFAULT_NAVIGATION_BUDGET.timeoutMs,
      "timeoutMs",
    );
    const maxSteps = budgetValue(
      options.maxSteps,
      DEFAULT_NAVIGATION_BUDGET.maxSteps,
      "maxSteps",
    );
    const maxIdleSteps = budgetValue(
      options.maxIdleSteps,
      DEFAULT_NAVIGATION_BUDGET.maxIdleSteps,
      "maxIdleSteps",
    );
    const waitUntil = options.waitUntil ?? defaultWaitUntil;
    const signal = options.signal;
    const owner = this.#owner;
    const tab = this.raw;

    let steps = 0;
    let idleSteps = 0;
    let lastInFlight = 0;
    let contentCommitted = !freshNavigation;
    let contentAt: number | null = freshNavigation ? null : startedAt;
    let navigatedSeen = false;
    let loadFired = false;
    let domContentLoaded = false;
    let networkIdleSince: number | null = null;
    let steppedAt = startedAt;

    const finish = (
      ok: boolean,
      reason: NavigationReason,
      error?: string,
    ): NavigationResult => {
      const response = ok ? tab.lastResponse?.() : undefined;
      return {
        ok,
        reason,
        url: safeTabUrl(tab),
        steps,
        idleSteps,
        elapsedMs: Math.round(nowMs() - startedAt),
        ...(error === undefined ? {} : { error }),
        ...(response === undefined
          ? {}
          : {
              status: response.status,
              headers: response.headers.map((header) => ({ ...header })),
            }),
      };
    };

    const remainingBudgetMs = (): number =>
      Math.max(0, timeoutMs - (nowMs() - startedAt));

    const idleWaitMs = (): number => {
      const budget = remainingBudgetMs();
      switch (waitUntil) {
        case "networkidle":
          if (!contentCommitted) return Math.min(budget, 1);
          return Math.min(
            budget,
            PUMP_SLICE_MS,
            Math.max(
              0,
              NETWORK_IDLE_MS - (nowMs() - (networkIdleSince ?? steppedAt)),
            ),
          );
        case "quiet":
          if (!contentCommitted) return Math.min(budget, 1);
          return Math.min(
            budget,
            PUMP_SLICE_MS,
            Math.max(
              0,
              POST_MOUNT_SETTLE_MS - (nowMs() - (contentAt ?? startedAt)),
            ),
          );
        case "load":
        case "domcontentloaded":
          return Math.min(budget, 1);
        default: {
          const exhaustive: never = waitUntil;
          return exhaustive;
        }
      }
    };

    const waitBudgeted = async (waitMs: number): Promise<void> => {
      const budget = remainingBudgetMs();
      if (budget === 0) return;
      await this.#wakeups.wait(
        owner,
        Math.max(1, Math.min(waitMs, budget)),
        signal,
      );
    };

    for (;;) {
      if (signal?.aborted === true) {
        return finish(false, "aborted");
      }

      const loopStartedAt = nowMs();
      if (loopStartedAt - startedAt >= timeoutMs) {
        return finish(false, "timeout");
      }
      if (steps >= maxSteps) {
        return finish(false, "step-cap");
      }

      const delay = this.#run(() => tab.step());
      steps += 1;
      steppedAt = nowMs();
      const events = tab.events();
      this.#deliverEvents(events);

      let navigationFailed: string | undefined;
      let lifecycleEvent = false;
      for (const entry of events) {
        if (entry.frame !== 0n) continue;
        const event = entry.event;
        switch (event.tag) {
          case "navigation-failed":
            navigationFailed = event.val;
            break;
          case "navigated":
            if (contentCommitted) {
              contentCommitted = false;
              contentAt = null;
              loadFired = false;
              domContentLoaded = false;
            }
            navigatedSeen = true;
            break;
          case "dom-content-loaded":
            domContentLoaded = true;
            lifecycleEvent = true;
            break;
          case "load":
            loadFired = true;
            lifecycleEvent = true;
            break;
          case "history-updated":
          case "history-traversal":
          case "timer":
          case "fetch":
          case "fetch-failed":
          case "script-failed":
            break;
        }
      }

      if (navigationFailed !== undefined) {
        return finish(false, "navigation-failed", navigationFailed);
      }

      const inFlight = this.#bridge.inFlightFor(owner);
      if (
        !contentCommitted &&
        (lifecycleEvent ||
          (navigatedSeen && inFlight === 0 && tabHasContent(tab)))
      ) {
        contentCommitted = true;
        if (contentAt === null) contentAt = steppedAt;
      }

      if (inFlight > 0) {
        idleSteps = 0;
        networkIdleSince = null;
      } else {
        if (inFlight < lastInFlight) idleSteps = 0;
        networkIdleSince ??= steppedAt;
        idleSteps += 1;
      }
      lastInFlight = inFlight;

      const sinceContent =
        contentAt === null ? steppedAt - startedAt : steppedAt - contentAt;

      if (contentCommitted) {
        switch (waitUntil) {
          case "domcontentloaded":
            if (domContentLoaded) return finish(true, "domcontentloaded");
            break;
          case "load":
            if (loadFired) return finish(true, "load");
            break;
          case "networkidle":
            if (
              inFlight === 0 &&
              networkIdleSince !== null &&
              steppedAt - networkIdleSince >= NETWORK_IDLE_MS
            ) {
              return finish(true, "networkidle");
            }
            break;
          case "quiet":
            if (
              inFlight === 0 &&
              (loadFired || sinceContent >= POST_MOUNT_SETTLE_MS)
            ) {
              return finish(true, loadFired ? "load" : "quiet");
            }
            break;
          default: {
            const exhaustive: never = waitUntil;
            return exhaustive;
          }
        }
      }

      if (idleSteps > maxIdleSteps) {
        return finish(false, "step-cap");
      }

      if (delay === undefined) {
        const waitMs =
          inFlight > 0
            ? Math.min(PUMP_SLICE_MS, remainingBudgetMs())
            : idleWaitMs();
        await waitBudgeted(waitMs);
        continue;
      }

      const delayMs = Number(delay);
      if (inFlight > 0) {
        await waitBudgeted(
          Math.max(MIN_LOAD_TICK_MS, Math.min(delayMs, PUMP_SLICE_MS)),
        );
      } else if (delayMs > 0) {
        await waitBudgeted(Math.min(delayMs, PUMP_SLICE_MS));
      } else if (
        contentCommitted &&
        (waitUntil === "networkidle" || waitUntil === "quiet")
      ) {
        await waitBudgeted(Math.max(1, idleWaitMs()));
      }
    }
  }

  #run<T>(operation: () => T): T {
    return this.#router.run({ tab: this, context: this.#context }, operation);
  }

  #deliverEvents(events: readonly FrameEvent[]): void {
    const listener = this.#eventListener;
    if (listener === undefined) return;
    for (const event of events) listener(event);
  }

  #assertLive(): void {
    if (this.#disposed) throw new BrowserDisposedError("BrowserTab");
  }
}

export async function createTinyBrowser(
  options: TinyBrowserOptions,
): Promise<TinyBrowser> {
  const wakeups = new OwnerWakeups();
  const wake = new WakeBus();
  const bridge = new HostBridge({
    transport: options.transport,
    onWake: (owner) => {
      wakeups.wake(owner);
      wake.emit();
      options.onWake?.(owner);
    },
    ...(options.onError === undefined ? {} : { onError: options.onError }),
  });
  const wasi = options.wasi ?? createMinimalWasi();
  const router = new PromptRouter(options.onUserPrompt);
  const imports = {
    ...wasi,
    [HOST_INTERFACE]: {
      startFetch: bridge.startFetch,
      cancelFetch: bridge.cancelFetch,
      userPrompt: (
        frame: bigint,
        kind: PromptKind,
        message: string,
        defaultValue: string | undefined,
      ): PromptOutcome => router.handle(frame, kind, message, defaultValue),
    },
  };

  const root = await options.instantiate(options.module, imports);
  bridge.bind(root.engine);
  return new TinyBrowser(root, bridge, wakeups, router, wake, options);
}
