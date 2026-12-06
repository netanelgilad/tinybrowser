import type {
  AxNode,
  AxTree,
  AxTreeOptions,
  ContentSize,
  CoreModuleLoader,
  DomError,
  DomRect,
  EngineExports,
  FetchHeader,
  FetchOutcome,
  FetchRequest,
  FrameEvent,
  FrameInfo,
  Instantiate,
  NavigationResponse,
  NodeHandle,
  NodeState,
  PromptKind,
  PromptOutcome,
  RawContext,
  RawEngine,
  RawGotoOutcome,
  RawInputEvent,
  RawOpenedTab,
  RawScreenshotRequest,
  RawTab,
  RenderedFrame,
  UploadFile,
  WitCookie,
  WitHistoryEntry,
  WitOriginStorage,
  WitStorageEntry,
  WitStorageState,
  WitTabState,
} from "../src/types";

export interface MockScenario {
  network?: boolean;
  neverLoad?: boolean;
  navigationError?: string;
  stepDelay?: bigint;
  htmlText?: string;
  staleEvents?: boolean;
  response?: { status: number; headers: FetchHeader[] };
  prompt?: {
    kind: PromptKind;
    message: string;
    defaultValue?: string;
  };
}

export interface MockState {
  scenario: MockScenario;
  contexts: MockContext[];
  tabs: MockTab[];
  fonts: Uint8Array[];
  completions: Array<{ id: bigint; outcome: FetchOutcome }>;
  startFetchCalls: FetchRequest[];
  cancelFetchCalls: bigint[];
  startFetch: ((request: FetchRequest) => boolean) | undefined;
  cancelFetch: ((id: bigint) => void) | undefined;
  stopCalls: number;
  nextFetchId: bigint;
  nextOwner: bigint;
  evalBoundedCalls: Array<{ source: string; timeoutMs: bigint }>;
  renderCalls: number;
  reloadCalls: number;
  importedStorageStates: WitStorageState[];
  importedTabStates: WitTabState[];
  contextInitScripts: string[];
  tabInitScripts: string[];
  initScriptId: bigint;
  contextInitScriptIds: Map<bigint, string>;
  tabInitScriptIds: Map<bigint, string>;
  bindingNames: string[];
  inputEvents: RawInputEvent[];
  evalInCalls: Array<{ frame: bigint; source: string }>;
  evalBoundedInCalls: Array<{
    frame: bigint;
    source: string;
    timeoutMs: bigint;
  }>;
  axTreeCalls: Array<AxTreeOptions | undefined>;
  axTreeValue: AxTree;
  axNodeValue: AxNode | undefined;
  nodeBoxValue: DomRect | undefined;
  nodeQuadsValue: DomRect[];
  nodeStateValue: NodeState | undefined;
  nodeAttributesValue: Array<[string, string]>;
  focusNodeValue: NodeHandle | undefined;
  hitTestValue: NodeHandle | undefined;
  querySelectorValue: NodeHandle | undefined;
  querySelectorAllValue: NodeHandle[];
  queryCalls: Array<{ root: NodeHandle | undefined; selector: string }>;
  scrollCalls: NodeHandle[];
  domError: DomError | undefined;
  framesValue: FrameInfo[];
  contentSizeValue: ContentSize;
  generationValue: bigint;
  fileInputs: Array<{
    selector: string;
    files: UploadFile[];
    append: boolean;
  }>;
  extraHeaders: FetchHeader[];
  blockedUrls: string[];
  stopLoadingCalls: number;
  cacheCleared: number;
  cacheDisabled: boolean | undefined;
  screenshotRequests: RawScreenshotRequest[];
  screenshotResult: Uint8Array;
  openedTabs: RawOpenedTab[];
  closedTabs: bigint[];
  userPrompt:
    | ((
        frame: bigint,
        kind: PromptKind,
        message: string,
        defaultValue: string | undefined,
      ) => PromptOutcome)
    | undefined;
  promptCalls: Array<{
    frame: bigint;
    kind: PromptKind;
    message: string;
    defaultValue: string | undefined;
  }>;
  completeFetchResult: boolean;
  gotoSawPendingEvents: boolean;
}

export class MockTab implements RawTab {
  readonly state: MockState;
  readonly ownerValue: bigint;
  readonly #events: FrameEvent[] = [];
  readonly #sessionStorage = new Map<string, WitStorageEntry[]>();
  #url: string;
  #title = "Mock Tab";
  #text: string;
  #userAgent = "tinybrowser";
  #history: WitHistoryEntry[];
  #historyIndex = 0;
  #pendingFetchId: bigint | undefined;
  #pendingFetchIsPage = false;
  #fetchCompleted = false;
  #loadEmitted = false;
  #navigationErrorPending: string | undefined;
  #lastResponse: NavigationResponse | undefined;
  readonly #windowId: bigint;
  #windowOpener: bigint | undefined;
  #closed = false;

  constructor(state: MockState, url: string, html: string) {
    this.state = state;
    this.ownerValue = state.nextOwner;
    state.nextOwner += 1n;
    this.#windowId = this.ownerValue;
    this.#url = url;
    this.#text = html;
    this.#history = [{ tag: "remote", val: url }];
    if (state.scenario.staleEvents === true) {
      this.#events.push({ frame: 0n, event: { tag: "dom-content-loaded" } });
      this.#events.push({ frame: 0n, event: { tag: "load" } });
    }
  }

  mount(url: string, html: string): void {
    this.#url = url;
    this.#text = html.length === 0 ? (this.state.scenario.htmlText ?? "") : html;
    this.#lastResponse = undefined;
    this.#events.push({ frame: 0n, event: { tag: "navigated", val: url } });
    this.#loadEmitted = false;
    this.#history = [{ tag: "remote", val: url }];
    this.#historyIndex = 0;
  }

  goto(url: string): RawGotoOutcome {
    if (this.#events.length > 0) this.state.gotoSawPendingEvents = true;
    this.#url = url;
    this.#text = this.state.scenario.htmlText ?? "mock document";
    this.#recordResponse(url);
    this.#events.push({ frame: 0n, event: { tag: "navigated", val: url } });
    this.#loadEmitted = false;
    this.#history = this.#history.slice(0, this.#historyIndex + 1);
    this.#history.push({ tag: "remote", val: url });
    this.#historyIndex = this.#history.length - 1;

    if (this.state.scenario.navigationError !== undefined) {
      this.#navigationErrorPending = this.state.scenario.navigationError;
      return "cross-document";
    }
    if (this.state.scenario.network === true) this.#startFetch();
    return "cross-document";
  }

  back(): boolean {
    if (this.#historyIndex <= 0) return false;
    this.#historyIndex -= 1;
    this.#restoreHistoryUrl();
    return true;
  }

  forward(): boolean {
    if (this.#historyIndex >= this.#history.length - 1) return false;
    this.#historyIndex += 1;
    this.#restoreHistoryUrl();
    return true;
  }

  reload(): void {
    this.state.reloadCalls += 1;
    const entry = this.#history[this.#historyIndex];
    if (entry === undefined) return;
    if (entry.tag === "remote") {
      this.#url = entry.val;
      this.#text = this.state.scenario.htmlText ?? "mock document";
    } else {
      this.#url = entry.val[0];
      this.#text =
        entry.val[1].length === 0
          ? (this.state.scenario.htmlText ?? "")
          : entry.val[1];
    }
    this.#recordResponse(this.#url);
    this.#events.push({ frame: 0n, event: { tag: "navigated", val: this.#url } });
    this.#loadEmitted = false;
    if (this.state.scenario.network === true) this.#startFetch();
  }

  canGoBack(): boolean {
    return this.#historyIndex > 0;
  }

  canGoForward(): boolean {
    return this.#historyIndex < this.#history.length - 1;
  }

  owner(): bigint {
    return this.ownerValue;
  }

  url(): string {
    return this.#url;
  }

  title(): string {
    return this.#title;
  }

  text(): string {
    return this.#text;
  }

  eval(source: string): string {
    const prompt = this.state.scenario.prompt;
    if (prompt !== undefined && this.state.userPrompt !== undefined) {
      const outcome = this.state.userPrompt(
        0n,
        prompt.kind,
        prompt.message,
        prompt.defaultValue,
      );
      return JSON.stringify(outcome);
    }
    return source;
  }

  evalBounded(source: string, timeoutMs: bigint): string {
    this.state.evalBoundedCalls.push({ source, timeoutMs });
    return source;
  }

  evalIn(frame: bigint, source: string): string {
    this.state.evalInCalls.push({ frame, source });
    return source;
  }

  evalBoundedIn(frame: bigint, source: string, timeoutMs: bigint): string {
    this.state.evalBoundedInCalls.push({ frame, source, timeoutMs });
    return source;
  }

  frames(): FrameInfo[] {
    return this.state.framesValue;
  }

  contentSize(frame: bigint): ContentSize {
    this.#throwDom();
    void frame;
    return this.state.contentSizeValue;
  }

  documentGeneration(frame: bigint): bigint {
    this.#throwDom();
    void frame;
    return this.state.generationValue;
  }

  axTree(options: AxTreeOptions | undefined): AxTree {
    this.state.axTreeCalls.push(options);
    return this.state.axTreeValue;
  }

  axNode(node: NodeHandle): AxNode {
    this.#throwDom();
    void node;
    if (this.state.axNodeValue === undefined) {
      throw new Error("mock axNodeValue is not configured");
    }
    return this.state.axNodeValue;
  }

  nodeBox(node: NodeHandle): DomRect | undefined {
    this.#throwDom();
    void node;
    return this.state.nodeBoxValue;
  }

  nodeQuads(node: NodeHandle): DomRect[] {
    this.#throwDom();
    void node;
    return this.state.nodeQuadsValue;
  }

  nodeState(node: NodeHandle): NodeState {
    this.#throwDom();
    void node;
    if (this.state.nodeStateValue === undefined) {
      throw new Error("mock nodeStateValue is not configured");
    }
    return this.state.nodeStateValue;
  }

  nodeAttributes(node: NodeHandle): Array<[string, string]> {
    this.#throwDom();
    void node;
    return this.state.nodeAttributesValue;
  }

  scrollIntoView(node: NodeHandle): void {
    this.#throwDom();
    this.state.scrollCalls.push(node);
  }

  focusNode(node: NodeHandle): NodeHandle | undefined {
    this.#throwDom();
    void node;
    return this.state.focusNodeValue;
  }

  hitTest(x: number, y: number): NodeHandle | undefined {
    void x;
    void y;
    return this.state.hitTestValue;
  }

  querySelector(
    root: NodeHandle | undefined,
    selector: string,
  ): NodeHandle | undefined {
    this.#throwDom();
    this.state.queryCalls.push({ root, selector });
    return this.state.querySelectorValue;
  }

  querySelectorAll(
    root: NodeHandle | undefined,
    selector: string,
  ): NodeHandle[] {
    this.#throwDom();
    this.state.queryCalls.push({ root, selector });
    return this.state.querySelectorAllValue;
  }

  setFileInput(
    selector: string,
    files: UploadFile[],
    append: boolean,
  ): void {
    this.state.fileInputs.push({ selector, files, append });
  }

  setExtraHeaders(headers: FetchHeader[]): void {
    this.state.extraHeaders = headers;
  }

  setBlockedUrls(patterns: string[]): void {
    this.state.blockedUrls = patterns;
  }

  stopLoading(): void {
    this.state.stopLoadingCalls += 1;
  }

  screenshot(request: RawScreenshotRequest): Uint8Array {
    this.state.screenshotRequests.push(request);
    return this.state.screenshotResult;
  }

  dispatchInput(event: RawInputEvent): void {
    this.state.inputEvents.push(event);
  }

  windowId(): bigint | undefined {
    return this.#windowId;
  }

  windowOpener(): bigint | undefined {
    return this.#windowOpener;
  }

  isClosed(): boolean {
    return this.#closed;
  }

  setUserAgent(value?: string): void {
    this.#userAgent = value ?? "tinybrowser";
  }

  userAgent(): string {
    return this.#userAgent;
  }

  setViewport(_width: number, _height: number): void {}

  setDeviceScaleFactor(_value: number): void {}

  deviceScaleFactor(): number {
    return 1;
  }

  render(width: number, height: number): RenderedFrame {
    this.state.renderCalls += 1;
    return {
      width,
      height,
      rgba: new Uint8Array(width * height * 4),
    };
  }

  step(): bigint | undefined {
    if (this.#navigationErrorPending !== undefined) {
      const message = this.#navigationErrorPending;
      this.#navigationErrorPending = undefined;
      this.#events.push({
        frame: 0n,
        event: { tag: "navigation-failed", val: message },
      });
      return this.state.scenario.stepDelay;
    }

    if (this.state.scenario.neverLoad === true) {
      return this.state.scenario.stepDelay ?? 0n;
    }

    if (this.#pendingFetchId !== undefined && !this.#fetchCompleted) {
      return undefined;
    }

    if (this.#pendingFetchId !== undefined) {
      const pageFetch = this.#pendingFetchIsPage;
      this.#pendingFetchId = undefined;
      this.#pendingFetchIsPage = false;
      if (pageFetch) return this.state.scenario.stepDelay;
      this.#emitLifecycle();
      return 0n;
    }

    if (!this.#loadEmitted) {
      this.#emitLifecycle();
      return 0n;
    }

    return this.state.scenario.stepDelay;
  }

  events(): FrameEvent[] {
    return this.#events.splice(0, this.#events.length);
  }

  sessionStorage(origin: string): WitStorageEntry[] {
    const entries = this.#sessionStorage.get(origin) ?? [];
    return entries.map(({ key, value }) => ({ key, value }));
  }

  clearSessionStorage(origin: string): void {
    this.#sessionStorage.delete(origin);
  }

  exportTabState(): WitTabState {
    return {
      url: this.#url,
      history: this.#history.map((entry) =>
        entry.tag === "remote"
          ? { tag: "remote", val: entry.val }
          : { tag: "local", val: [entry.val[0], entry.val[1]] },
      ),
      historyIndex: this.#historyIndex,
      sessionStorage: [...this.#sessionStorage].map(([origin, entries]) => ({
        origin,
        entries: entries.map(({ key, value }) => ({ key, value })),
      })),
    };
  }

  importTabState(state: WitTabState): void {
    this.state.importedTabStates.push(state);
    this.#url = state.url;
    this.#history = state.history;
    this.#historyIndex = state.historyIndex;
    this.#sessionStorage.clear();
    for (const origin of state.sessionStorage) {
      this.#sessionStorage.set(origin.origin, origin.entries);
    }
  }

  lastResponse(): NavigationResponse | undefined {
    if (this.#lastResponse === undefined) return undefined;
    return {
      url: this.#lastResponse.url,
      status: this.#lastResponse.status,
      headers: this.#lastResponse.headers.map((header) => ({ ...header })),
    };
  }

  addInitScript(script: string): bigint {
    const id = this.state.initScriptId;
    this.state.initScriptId += 1n;
    this.state.tabInitScripts.push(script);
    this.state.tabInitScriptIds.set(id, script);
    return id;
  }

  removeInitScript(id: bigint): void {
    const script = this.state.tabInitScriptIds.get(id);
    if (script === undefined) return;
    this.state.tabInitScriptIds.delete(id);
    const index = this.state.tabInitScripts.indexOf(script);
    if (index >= 0) this.state.tabInitScripts.splice(index, 1);
  }

  addBinding(name: string): void {
    this.state.bindingNames.push(name);
  }

  close(): void {
    this.#closed = true;
    this.state.closedTabs.push(this.#windowId);
  }

  receiveFetch(id: bigint): boolean {
    if (this.#pendingFetchId !== id) return false;
    this.#fetchCompleted = true;
    return true;
  }

  startPageFetch(): void {
    this.#startFetch(true);
  }

  [Symbol.dispose](): void {}

  #throwDom(): void {
    const payload = this.state.domError;
    if (payload === undefined) return;
    const error = new Error("mock dom error");
    Object.defineProperty(error, "payload", {
      value: payload,
      enumerable: false,
    });
    throw error;
  }

  #emitLifecycle(): void {
    this.#loadEmitted = true;
    this.#text = this.state.scenario.htmlText ?? "mock document";
    this.#events.push({ frame: 0n, event: { tag: "dom-content-loaded" } });
    this.#events.push({ frame: 0n, event: { tag: "load" } });
  }

  #startFetch(page = false): void {
    const id = this.state.nextFetchId;
    this.state.nextFetchId += 1n;
    this.#pendingFetchId = id;
    this.#pendingFetchIsPage = page;
    this.#fetchCompleted = false;
    const request: FetchRequest = {
      id,
      owner: this.ownerValue,
      method: "GET",
      url: this.#url,
      headers: [{ name: "accept", value: "text/html" }],
      maxBodyBytes: 1_000_000n,
    };
    this.state.startFetchCalls.push(request);
    const started =
      this.state.startFetch === undefined
        ? false
        : this.state.startFetch(request);
    if (!started) {
      this.#pendingFetchId = undefined;
      this.#pendingFetchIsPage = false;
      this.#fetchCompleted = true;
    }
  }

  #restoreHistoryUrl(): void {
    const entry = this.#history[this.#historyIndex];
    if (entry === undefined) return;
    this.#url = entry.tag === "remote" ? entry.val : entry.val[1];
    this.#recordResponse(this.#url);
    this.#events.push({ frame: 0n, event: { tag: "navigated", val: this.#url } });
    this.#loadEmitted = false;
  }

  #recordResponse(url: string): void {
    const response = this.state.scenario.response;
    this.#lastResponse =
      response === undefined
        ? undefined
        : {
            url,
            status: response.status,
            headers: response.headers.map((header) => ({ ...header })),
          };
  }
}

export class MockContext implements RawContext {
  readonly state: MockState;
  readonly timeZone: string | undefined;
  readonly #userAgent: string;
  readonly #cookies: WitCookie[] = [];
  readonly #localStorage = new Map<string, WitStorageEntry[]>();
  readonly #indexedDb = new Map<string, WitStorageEntry[]>();

  constructor(state: MockState, userAgent?: string, timeZone?: string) {
    this.state = state;
    this.timeZone = timeZone;
    this.#userAgent = userAgent ?? "tinybrowser";
    state.contexts.push(this);
  }

  userAgent(): string {
    return this.#userAgent;
  }

  openTab(url: string, html: string): RawTab {
    const tab = new MockTab(this.state, url, html);
    this.state.tabs.push(tab);
    return tab;
  }

  cookies(): WitCookie[] {
    return this.#cookies.map((cookie) => ({ ...cookie }));
  }

  setCookie(_url: string, _header: string): boolean {
    return true;
  }

  clearCookies(): void {
    this.#cookies.length = 0;
  }

  localStorage(origin: string): WitStorageEntry[] {
    const entries = this.#localStorage.get(origin) ?? [];
    return entries.map(({ key, value }) => ({ key, value }));
  }

  clearLocalStorage(origin: string): void {
    this.#localStorage.delete(origin);
  }

  exportStorageState(): WitStorageState {
    return {
      cookies: this.#cookies.map((cookie) => ({ ...cookie })),
      localStorage: [...this.#localStorage].map(([origin, entries]) => ({
        origin,
        entries: entries.map(({ key, value }) => ({ key, value })),
      })),
      indexedDb: [...this.#indexedDb].map(([origin, entries]) => ({
        origin,
        entries: entries.map(({ key, value }) => ({ key, value })),
      })),
    };
  }

  importStorageState(state: WitStorageState): void {
    this.state.importedStorageStates.push(state);
    this.#cookies.length = 0;
    this.#cookies.push(...state.cookies);
    this.#localStorage.clear();
    for (const origin of state.localStorage) {
      this.#localStorage.set(origin.origin, origin.entries);
    }
    this.#indexedDb.clear();
    for (const origin of state.indexedDb) {
      this.#indexedDb.set(origin.origin, origin.entries);
    }
  }

  addInitScript(script: string): bigint {
    const id = this.state.initScriptId;
    this.state.initScriptId += 1n;
    this.state.contextInitScripts.push(script);
    this.state.contextInitScriptIds.set(id, script);
    return id;
  }

  removeInitScript(id: bigint): void {
    const script = this.state.contextInitScriptIds.get(id);
    if (script === undefined) return;
    this.state.contextInitScriptIds.delete(id);
    const index = this.state.contextInitScripts.indexOf(script);
    if (index >= 0) this.state.contextInitScripts.splice(index, 1);
  }

  clearCache(): void {
    this.state.cacheCleared += 1;
  }

  setCacheDisabled(disabled: boolean): void {
    this.state.cacheDisabled = disabled;
  }

  takeOpenedTabs(): RawOpenedTab[] {
    return this.state.openedTabs.splice(0, this.state.openedTabs.length);
  }

  takeClosedTabs(): BigUint64Array {
    return new BigUint64Array(
      this.state.closedTabs.splice(0, this.state.closedTabs.length),
    );
  }

  [Symbol.dispose](): void {}
}

export function createMockState(scenario: MockScenario = {}): MockState {
  return {
    scenario,
    contexts: [],
    tabs: [],
    fonts: [],
    completions: [],
    startFetchCalls: [],
    cancelFetchCalls: [],
    startFetch: undefined,
    cancelFetch: undefined,
    stopCalls: 0,
    nextFetchId: 1n,
    nextOwner: 1n,
    evalBoundedCalls: [],
    renderCalls: 0,
    reloadCalls: 0,
    importedStorageStates: [],
    importedTabStates: [],
    contextInitScripts: [],
    tabInitScripts: [],
    initScriptId: 1n,
    contextInitScriptIds: new Map(),
    tabInitScriptIds: new Map(),
    bindingNames: [],
    inputEvents: [],
    evalInCalls: [],
    evalBoundedInCalls: [],
    axTreeCalls: [],
    axTreeValue: {
      nodes: [],
      truncated: false,
      mutationEpoch: 0n,
    },
    axNodeValue: undefined,
    nodeBoxValue: undefined,
    nodeQuadsValue: [],
    nodeStateValue: undefined,
    nodeAttributesValue: [],
    focusNodeValue: undefined,
    hitTestValue: undefined,
    querySelectorValue: undefined,
    querySelectorAllValue: [],
    queryCalls: [],
    scrollCalls: [],
    domError: undefined,
    framesValue: [{ id: 0n, url: "about:blank" }],
    contentSizeValue: { width: 0, height: 0 },
    generationValue: 1n,
    fileInputs: [],
    extraHeaders: [],
    blockedUrls: [],
    stopLoadingCalls: 0,
    cacheCleared: 0,
    cacheDisabled: undefined,
    screenshotRequests: [],
    screenshotResult: new Uint8Array([137, 80, 78, 71]),
    openedTabs: [],
    closedTabs: [],
    userPrompt: undefined,
    promptCalls: [],
    completeFetchResult: false,
    gotoSawPendingEvents: false,
  };
}

export function createMockEngine(state: MockState): RawEngine {
  return {
    Context: class extends MockContext {
      constructor(userAgent?: string, timeZone?: string) {
        super(state, userAgent, timeZone);
      }
    },
    registerFont: (data: Uint8Array): number => {
      state.fonts.push(data);
      return 1;
    },
    completeFetch: (id: bigint, outcome: FetchOutcome): boolean => {
      state.completions.push({ id, outcome });
      const tab = state.tabs.find((candidate) => candidate.receiveFetch(id));
      return tab === undefined ? state.completeFetchResult : true;
    },
  };
}

export function createMockInstantiate(
  state: MockState,
  engine: RawEngine = createMockEngine(state),
): Instantiate {
  return async (_module, imports): Promise<EngineExports> => {
    const host: unknown = Reflect.get(imports, "tinybrowser:browser/host");
    if (typeof host !== "object" || host === null) {
      throw new Error("mock instantiate is missing tinybrowser:browser/host");
    }
    const startFetch: unknown = Reflect.get(host, "startFetch");
    const cancelFetch: unknown = Reflect.get(host, "cancelFetch");
    const userPrompt: unknown = Reflect.get(host, "userPrompt");
    if (
      typeof startFetch !== "function" ||
      typeof cancelFetch !== "function" ||
      typeof userPrompt !== "function"
    ) {
      throw new Error("mock instantiate is missing host functions");
    }
    state.startFetch = (request) =>
      Boolean(Reflect.apply(startFetch, host, [request]));
    state.cancelFetch = (id) => {
      state.cancelFetchCalls.push(id);
      Reflect.apply(cancelFetch, host, [id]);
    };
    state.userPrompt = (frame, kind, message, defaultValue) => {
      state.promptCalls.push({ frame, kind, message, defaultValue });
      return Reflect.apply(userPrompt, host, [
        frame,
        kind,
        message,
        defaultValue,
      ]) as PromptOutcome;
    };
    return {
      engine,
      _util: {
        stop: () => {
          state.stopCalls += 1;
        },
      },
    };
  };
}

export interface MockModule {
  state: MockState;
  engine: RawEngine;
  instantiate: Instantiate;
}

export function createMockModule(scenario: MockScenario = {}): MockModule {
  const state = createMockState(scenario);
  const engine = createMockEngine(state);
  return {
    state,
    engine,
    instantiate: createMockInstantiate(state, engine),
  };
}

export const unusedModuleLoader: CoreModuleLoader = () => {
  throw new Error("the mock instantiate does not load core modules");
};
