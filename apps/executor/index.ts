import {
  array,
  boolean,
  defineApp,
  json,
  mutation,
  number,
  object,
  query,
  record,
  router,
  string,
} from "apps";
import {
  parseStorageState,
  parseTabState,
  type NavigationResult,
  type TabState,
} from "@tinybrowser/wasm";

import {
  type Action,
  parseActions,
  runActions,
} from "./act.js";
import {
  captureSnapshot,
  type CapturedSnapshot,
  pageSnapshot,
  recentErrors as keepErrors,
  withEphemeralTab,
  withSessionTab,
} from "./browser.js";
import { extractMarkdown, extractStructured } from "./content.js";
import {
  evalNavigationOptions,
  evalPage,
  navigationOptions,
  pageOutput,
} from "./navigation.js";
import { screenshotOutput, screenshotResult } from "./screenshot.js";
import type { ScrollMetrics, SnapshotResult } from "./snapshot.js";
import {
  cloneSession,
  configureSession,
  deleteSession,
  getSession,
  hasTab,
  listSessions,
  listTabs,
  loadSessionInfo,
  loadSnapshotState,
  loadStorageState,
  loadTabState,
  readArtifact,
  readLogs,
  saveArtifact,
  saveSessionState,
  type DialogPolicy,
  type LogKind,
  type SessionInfo,
  type SessionProfile,
  type StoredLogEntry,
} from "./store.js";

const DEFAULT_VIEWPORT = { width: 1280, height: 800 } as const;

const sessionIdSchema = string({
  minLength: 1,
  description:
    "Stable session identifier. A session owns its cookies, localStorage, indexedDB, tab history, and sessionStorage.",
});

const tabIdSchema = string({
  minLength: 1,
  description:
    'Tab identifier inside the session. Each tab keeps its own history and sessionStorage. Defaults to "main".',
}).default("main");

const urlSchema = string({
  minLength: 1,
  description: "Absolute http(s) URL to open.",
});

const waitUntilSchema = string({
  description:
    'When navigation counts as settled: "load" (default), "domcontentloaded", "networkidle", or "quiet".',
}).optional();

const timeoutMsSchema = number({
  description:
    "Navigation budget in milliseconds. Defaults to tinybrowser's 25000 ms.",
}).optional();

const maxStepsSchema = number({
  description:
    "Maximum engine steps for the navigation. Defaults to tinybrowser's 10000.",
}).optional();

const maxCharsSchema = number({
  description:
    "Maximum characters returned in text or Markdown. Larger results are truncated and saved as a paged artifact.",
}).optional();

const cookieSchema = object({
  name: string(),
  value: string(),
  domain: string(),
  path: string(),
  expires: number({
    description: "Unix seconds, or -1 for a session cookie.",
  }),
  httpOnly: boolean(),
  secure: boolean(),
  sameSite: string({
    description: '"Strict", "Lax", or "None".',
  }),
  hostOnly: boolean().optional(),
  sameSiteRaw: string({
    description: 'Only "Default" when present.',
  }).optional(),
  partitionKey: string().optional(),
});

const storageEntrySchema = object({
  key: string(),
  value: string(),
});

const originEntrySchema = object({
  name: string(),
  value: string(),
});

const storageOriginSchema = object({
  origin: string(),
  localStorage: array(originEntrySchema),
});

const indexedDbOriginSchema = object({
  origin: string(),
  entries: array(storageEntrySchema),
});

const storageStateSchema = object({
  cookies: array(cookieSchema),
  origins: array(storageOriginSchema),
  indexedDB: array(indexedDbOriginSchema).optional(),
});

const tabStateSchema = object({
  url: string(),
  history: array(json()),
  historyIndex: number(),
  sessionStorage: array(
    object({
      origin: string(),
      entries: array(storageEntrySchema),
    }),
  ),
});

const tabStateEntrySchema = object({
  tabId: string(),
  state: tabStateSchema,
});

const tabSummarySchema = object({
  tabId: string(),
  url: string(),
  historyIndex: number(),
  historyLength: number(),
  updatedAt: number(),
});

const viewportSchema = object({
  width: number(),
  height: number(),
  deviceScaleFactor: number({
    description: "Device pixels per CSS pixel. Defaults to 1.",
  }).optional(),
});

const headerSchema = object({
  name: string(),
  value: string(),
});

const profileSchema = object({
  label: string().optional(),
  userAgent: string().optional(),
  viewport: viewportSchema.optional(),
  extraHeaders: array(headerSchema).optional(),
  blockedUrls: array(string()).optional(),
  initScripts: array(string()).optional(),
  dialogPolicy: string({
    description: '"accept" or "dismiss". Defaults to "dismiss".',
  }).optional(),
});

const sessionInfoOutput = object({
  sessionId: string(),
  exists: boolean(),
  userAgent: string().optional(),
  createdAt: number().optional(),
  updatedAt: number().optional(),
  cookieCount: number(),
  localStorageOrigins: array(string()),
  indexedDbOrigins: array(string()),
  localStorageEntryCount: number(),
  indexedDbEntryCount: number(),
  tabs: array(tabSummarySchema),
  profile: profileSchema,
});

const sessionSummarySchema = object({
  sessionId: string(),
  createdAt: number(),
  updatedAt: number(),
  tabCount: number(),
  cookieCount: number(),
  profile: profileSchema,
});

const exportStateOutput = object({
  sessionId: string(),
  tabId: string().optional(),
  storageState: storageStateSchema,
  tabState: tabStateSchema.optional(),
  profile: profileSchema,
  tabs: array(tabStateEntrySchema),
});

const importStateOutput = object({
  sessionId: string(),
  cookieCount: number(),
  localStorageOrigins: number(),
  indexedDbOrigins: number(),
  tabId: string().optional(),
});

const deleteSessionOutput = object({
  sessionId: string(),
  deleted: boolean(),
  cookiesDeleted: number(),
  localStorageDeleted: number(),
  indexedDbDeleted: number(),
  tabsDeleted: number(),
  historyDeleted: number(),
  sessionStorageDeleted: number(),
  snapshotsDeleted: number(),
  logsDeleted: number(),
  artifactsDeleted: number(),
});

const scrollSchema = object({
  x: number(),
  y: number(),
  viewportWidth: number(),
  viewportHeight: number(),
  pageWidth: number(),
  pageHeight: number(),
});

const refEntrySchema = object({
  ref: string(),
  role: string(),
  name: string().optional(),
  value: string().optional(),
  states: array(string()),
  frame: string(),
  node: string(),
  documentGeneration: string(),
  nth: number(),
  fingerprint: string(),
});

const truncationSchema = object({
  text: boolean(),
  refs: boolean(),
  totalChars: number(),
  totalRefs: number(),
  omittedLines: number(),
});

const snapshotOutput = object({
  snapshotId: string(),
  url: string(),
  title: string(),
  statusCode: number().optional(),
  text: string(),
  refs: array(refEntrySchema),
  scroll: scrollSchema,
  truncated: truncationSchema,
  handle: string().optional(),
});

const logEntrySchema = object({
  kind: string(),
  level: string(),
  text: string(),
});

const storedLogEntrySchema = object({
  id: number(),
  kind: string(),
  level: string(),
  text: string(),
  count: number(),
  readAt: json(),
  createdAt: number(),
});

const recentErrorsSchema = array(logEntrySchema);

const navigationResultSchema = object({
  ok: boolean(),
  reason: string(),
  url: string(),
  steps: number(),
  idleSteps: number(),
  elapsedMs: number(),
  error: string().optional(),
  statusCode: number().optional(),
});

const navigationOutput = object({
  sessionId: string(),
  tabId: string(),
  ok: boolean(),
  reason: string(),
  url: string(),
  title: string(),
  text: string(),
  steps: number(),
  idleSteps: number(),
  elapsedMs: number(),
  error: string().optional(),
  statusCode: number().optional(),
  snapshot: snapshotOutput.optional(),
  recentErrors: recentErrorsSchema.optional(),
});

const readOutput = object({
  url: string(),
  title: string(),
  statusCode: number().optional(),
  markdown: string(),
  truncated: boolean(),
  totalChars: number(),
  handle: string().optional(),
});

const extractHeadingSchema = object({
  level: number(),
  text: string(),
});

const extractLinkSchema = object({
  text: string(),
  href: string(),
});

const extractFieldSchema = object({
  tag: string(),
  type: string().optional(),
  name: string().optional(),
  label: string().optional(),
  required: boolean(),
  value: string().optional(),
});

const extractFormSchema = object({
  id: string().optional(),
  name: string().optional(),
  action: string().optional(),
  method: string(),
  fields: array(extractFieldSchema),
});

const extractTableSchema = object({
  headers: array(string()),
  rows: array(array(string())),
});

const extractOutput = object({
  url: string(),
  title: string(),
  statusCode: number().optional(),
  jsonLd: array(json()),
  meta: record(string()),
  openGraph: record(string()),
  twitter: record(string()),
  canonical: string().optional(),
  headings: array(extractHeadingSchema),
  links: array(extractLinkSchema),
  linksTruncated: boolean(),
  forms: array(extractFormSchema),
  tables: array(extractTableSchema),
});

const clipSchema = object({
  x: number(),
  y: number(),
  width: number(),
  height: number(),
});

const actionOutput = object({
  ok: boolean(),
  changed: boolean(),
  navigated: boolean(),
  url: string(),
  title: string(),
  executed: number(),
  haltedAt: number().optional(),
  error: string().optional(),
  code: string().optional(),
});

const actOutput = object({
  sessionId: string(),
  tabId: string(),
  ok: boolean(),
  changed: boolean(),
  navigated: boolean(),
  url: string(),
  title: string(),
  executed: number(),
  haltedAt: number().optional(),
  error: string().optional(),
  code: string().optional(),
  snapshot: snapshotOutput,
  recentErrors: recentErrorsSchema,
});

const evalOutput = object({
  sessionId: string(),
  tabId: string(),
  url: string(),
  result: string().optional(),
  navigation: navigationResultSchema.optional(),
  recentErrors: recentErrorsSchema.optional(),
});

const logsOutput = object({
  entries: array(storedLogEntrySchema),
  total: number(),
  pageIndex: number(),
  pageSize: number(),
  hasMore: boolean(),
});

const moreOutput = object({
  handle: string(),
  kind: string(),
  chunk: string(),
  offset: number(),
  nextOffset: number().optional(),
  totalChars: number(),
  done: boolean(),
});

const sessionsListOutput = object({
  sessions: array(sessionSummarySchema),
});

const emptyTabState: TabState = {
  url: "about:blank",
  history: [],
  historyIndex: 0,
  sessionStorage: [],
};

function requireSession(
  sql: Parameters<typeof getSession>[0],
  sessionId: string,
): void {
  if (getSession(sql, sessionId) === undefined) {
    throw new Error(`session not found: ${sessionId}`);
  }
}

function requireSessionTab(
  sql: Parameters<typeof getSession>[0],
  sessionId: string,
  tabId: string,
): void {
  requireSession(sql, sessionId);
  if (!hasTab(sql, sessionId, tabId)) {
    throw new Error(`tab not found: ${tabId}`);
  }
}

function parseDialogPolicy(value: string): DialogPolicy {
  switch (value) {
    case "accept":
    case "dismiss":
      return value;
    default:
      throw new Error(
        `invalid dialogPolicy "${value}"; expected accept or dismiss`,
      );
  }
}

interface ProfileInput {
  readonly label?: string | undefined;
  readonly userAgent?: string | undefined;
  readonly viewport?:
    | {
        readonly width: number;
        readonly height: number;
        readonly deviceScaleFactor?: number | undefined;
      }
    | undefined;
  readonly extraHeaders?:
    | readonly { readonly name: string; readonly value: string }[]
    | undefined;
  readonly blockedUrls?: readonly string[] | undefined;
  readonly initScripts?: readonly string[] | undefined;
  readonly dialogPolicy?: string | undefined;
}

function toProfile(input: ProfileInput | undefined): SessionProfile {
  if (input === undefined) return {};
  return {
    ...(input.label === undefined ? {} : { label: input.label }),
    ...(input.userAgent === undefined ? {} : { userAgent: input.userAgent }),
    ...(input.viewport === undefined
      ? {}
      : {
          viewport: {
            width: input.viewport.width,
            height: input.viewport.height,
            ...(input.viewport.deviceScaleFactor === undefined
              ? {}
              : { deviceScaleFactor: input.viewport.deviceScaleFactor }),
          },
        }),
    ...(input.extraHeaders === undefined
      ? {}
      : {
          extraHeaders: input.extraHeaders.map((header) => ({
            name: header.name,
            value: header.value,
          })),
        }),
    ...(input.blockedUrls === undefined
      ? {}
      : { blockedUrls: [...input.blockedUrls] }),
    ...(input.initScripts === undefined
      ? {}
      : { initScripts: [...input.initScripts] }),
    ...(input.dialogPolicy === undefined
      ? {}
      : { dialogPolicy: parseDialogPolicy(input.dialogPolicy) }),
  };
}

function parseLogKind(value: string | undefined): LogKind | undefined {
  if (value === undefined) return undefined;
  switch (value) {
    case "console":
    case "pageerror":
    case "network":
      return value;
    default:
      throw new Error(
        `invalid log kind "${value}"; expected console, pageerror, or network`,
      );
  }
}

function ensureNavigation(result: NavigationResult): number | undefined {
  if (!result.ok) {
    throw new Error(
      `navigation failed: ${result.reason}${result.error === undefined ? "" : `: ${result.error}`}`,
    );
  }
  return result.status;
}

function snapshotOutputOf(
  captured: CapturedSnapshot,
  statusCode: number | undefined,
): {
  snapshotId: string;
  url: string;
  title: string;
  statusCode?: number;
  text: string;
  refs: SnapshotResult["refs"];
  scroll: ScrollMetrics;
  truncated: SnapshotResult["truncated"];
  handle?: string;
} {
  return {
    snapshotId: captured.result.snapshotId,
    url: captured.result.url,
    title: captured.result.title,
    ...(statusCode === undefined ? {} : { statusCode }),
    text: captured.result.text,
    refs: captured.result.refs,
    scroll: captured.result.scroll,
    truncated: captured.result.truncated,
    ...(captured.handle === undefined ? {} : { handle: captured.handle }),
  };
}

function sessionInfoJson(info: SessionInfo): {
  sessionId: string;
  exists: boolean;
  userAgent?: string;
  createdAt: number;
  updatedAt: number;
  cookieCount: number;
  localStorageOrigins: readonly string[];
  indexedDbOrigins: readonly string[];
  localStorageEntryCount: number;
  indexedDbEntryCount: number;
  tabs: SessionInfo["tabs"];
  profile: SessionProfile;
} {
  return {
    sessionId: info.session.id,
    exists: true,
    ...(info.session.userAgent === null
      ? {}
      : { userAgent: info.session.userAgent }),
    createdAt: info.session.createdAt,
    updatedAt: info.session.updatedAt,
    cookieCount: info.cookieCount,
    localStorageOrigins: info.localStorageOrigins,
    indexedDbOrigins: info.indexedDbOrigins,
    localStorageEntryCount: info.localStorageEntryCount,
    indexedDbEntryCount: info.indexedDbEntryCount,
    tabs: info.tabs,
    profile: info.profile,
  };
}

function logJson(entry: StoredLogEntry): {
  id: number;
  kind: string;
  level: string;
  text: string;
  count: number;
  readAt: number | null;
  createdAt: number;
} {
  return {
    id: entry.id,
    kind: entry.kind,
    level: entry.level,
    text: entry.text,
    count: entry.count,
    readAt: entry.readAt,
    createdAt: entry.createdAt,
  };
}

const navigate = mutation(
  {
    description:
      "Navigate a session tab to an absolute http(s) URL, wait for the requested lifecycle state, persist cookies, storage, history, and logs, and return the final page plus an optional accessibility snapshot and recent errors.",
    annotations: { openWorldHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      url: urlSchema,
      userAgent: string({
        description:
          "Override the session user agent for this call and future calls.",
      }).optional(),
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
      includeSnapshot: boolean({
        description:
          "Capture an accessibility snapshot after navigation and persist its refs.",
      }).optional(),
      maxChars: maxCharsSchema,
    }),
    output: navigationOutput,
  },
  async (ctx, input) =>
    withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (url, init) => ctx.fetch(url, init),
        ...(input.userAgent === undefined
          ? {}
          : { userAgent: input.userAgent }),
      },
      async (session) => {
        const result = await session.tab.goto(
          input.url,
          navigationOptions(input, ctx.signal),
        );
        const logs = session.drainLogs();
        const snapshot =
          input.includeSnapshot === true
            ? captureSnapshot(session.tab, {
                sql: ctx.sql,
                sessionId: input.sessionId,
                tabId: input.tabId,
                ...(input.maxChars === undefined
                  ? {}
                  : { maxChars: input.maxChars }),
              })
            : undefined;
        return {
          ...pageOutput(
            input.sessionId,
            input.tabId,
            pageSnapshot(session.tab),
            result,
          ),
          ...(result.status === undefined ? {} : { statusCode: result.status }),
          ...(snapshot === undefined
            ? {}
            : { snapshot: snapshotOutputOf(snapshot, result.status) }),
          recentErrors: keepErrors(logs),
        };
      },
    ),
);

const read = mutation(
  {
    description:
      "Read a page as Markdown. Give url without sessionId for a stateless read, or give sessionId to navigate or resume a persisted session tab.",
    annotations: { openWorldHint: true },
    input: object({
      url: urlSchema.optional(),
      sessionId: sessionIdSchema.optional(),
      tabId: tabIdSchema,
      onlyMainContent: boolean({
        description: "Extract main content only. Defaults to true.",
      }).optional(),
      maxChars: maxCharsSchema,
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
    }),
    output: readOutput,
  },
  async (ctx, input) => {
    const options = {
      ...(input.onlyMainContent === undefined
        ? {}
        : { onlyMainContent: input.onlyMainContent }),
      ...(input.maxChars === undefined ? {} : { maxChars: input.maxChars }),
    };
    if (input.sessionId === undefined) {
      if (input.url === undefined) {
        throw new Error("read needs url when sessionId is omitted");
      }
      const url = input.url;
      return withEphemeralTab({
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        work: async (tab) => {
          const result = await tab.goto(
            url,
            navigationOptions(input, ctx.signal),
          );
          const statusCode = ensureNavigation(result);
          const content = extractMarkdown(tab, options);
          return {
            url: tab.url(),
            title: tab.title(),
            ...(statusCode === undefined ? {} : { statusCode }),
            markdown: content.markdown,
            truncated: content.truncated,
            totalChars: content.totalChars,
          };
        },
      });
    }
    const sessionId = input.sessionId;
    return withSessionTab(
      ctx.sql,
      {
        sessionId,
        tabId: input.tabId,
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        restore: input.url === undefined,
        navigation: navigationOptions(input, ctx.signal),
      },
      async (session) => {
        const statusCode =
          input.url === undefined
            ? session.tab.lastResponse()?.status
            : ensureNavigation(
                await session.tab.goto(
                  input.url,
                  navigationOptions(input, ctx.signal),
                ),
              );
        const content = extractMarkdown(session.tab, options);
        const handle = content.truncated
          ? saveArtifact(ctx.sql, {
              sessionId,
              kind: "markdown",
              content: content.fullMarkdown,
            }).handle
          : undefined;
        return {
          url: session.tab.url(),
          title: session.tab.title(),
          ...(statusCode === undefined ? {} : { statusCode }),
          markdown: content.markdown,
          truncated: content.truncated,
          totalChars: content.totalChars,
          ...(handle === undefined ? {} : { handle }),
        };
      },
    );
  },
);

const snapshot = mutation(
  {
    description:
      "Capture an accessibility snapshot with stable refs for later browse.act calls. Give url without sessionId for a stateless snapshot, or give sessionId to snapshot a persisted tab.",
    annotations: { openWorldHint: true },
    input: object({
      url: urlSchema.optional(),
      sessionId: sessionIdSchema.optional(),
      tabId: tabIdSchema,
      interactiveOnly: boolean({
        description: "Include only actionable nodes and their labels.",
      }).optional(),
      includeFrames: boolean({
        description: "Include nodes inside iframes. Defaults to false.",
      }).optional(),
      maxChars: maxCharsSchema,
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
    }),
    output: snapshotOutput,
  },
  async (ctx, input) => {
    const options = {
      ...(input.interactiveOnly === undefined
        ? {}
        : { interactiveOnly: input.interactiveOnly }),
      ...(input.includeFrames === undefined
        ? {}
        : { includeFrames: input.includeFrames }),
      ...(input.maxChars === undefined ? {} : { maxChars: input.maxChars }),
    };
    if (input.sessionId === undefined) {
      if (input.url === undefined) {
        throw new Error("snapshot needs url when sessionId is omitted");
      }
      const url = input.url;
      return withEphemeralTab({
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        work: async (tab) => {
          const result = await tab.goto(
            url,
            navigationOptions(input, ctx.signal),
          );
          const statusCode = ensureNavigation(result);
          const captured = captureSnapshot(tab, options);
          return snapshotOutputOf(captured, statusCode);
        },
      });
    }
    const sessionId = input.sessionId;
    return withSessionTab(
      ctx.sql,
      {
        sessionId,
        tabId: input.tabId,
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        restore: input.url === undefined,
        navigation: navigationOptions(input, ctx.signal),
      },
      async (session) => {
        const statusCode =
          input.url === undefined
            ? session.tab.lastResponse()?.status
            : ensureNavigation(
                await session.tab.goto(
                  input.url,
                  navigationOptions(input, ctx.signal),
                ),
              );
        const captured = captureSnapshot(session.tab, {
          ...options,
          sql: ctx.sql,
          sessionId,
          tabId: input.tabId,
        });
        return snapshotOutputOf(captured, statusCode);
      },
    );
  },
);

const extract = mutation(
  {
    description:
      "Extract JSON-LD, meta tags, Open Graph, Twitter cards, headings, links, forms, and tables. Give url without sessionId for a stateless extraction, or give sessionId for a persisted tab.",
    annotations: { openWorldHint: true },
    input: object({
      url: urlSchema.optional(),
      sessionId: sessionIdSchema.optional(),
      tabId: tabIdSchema,
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
    }),
    output: extractOutput,
  },
  async (ctx, input) => {
    const run = (tab: Parameters<typeof extractStructured>[0], statusCode: number | undefined) => {
      const structured = extractStructured(tab);
      return {
        url: tab.url(),
        title: tab.title(),
        ...(statusCode === undefined ? {} : { statusCode }),
        jsonLd: structured.jsonLd.map((entry) =>
          JSON.parse(JSON.stringify(entry)),
        ),
        meta: structured.meta,
        openGraph: structured.openGraph,
        twitter: structured.twitter,
        ...(structured.canonical === undefined
          ? {}
          : { canonical: structured.canonical }),
        headings: structured.headings,
        links: structured.links,
        linksTruncated: structured.linksTruncated,
        forms: structured.forms,
        tables: structured.tables,
      };
    };
    if (input.sessionId === undefined) {
      if (input.url === undefined) {
        throw new Error("extract needs url when sessionId is omitted");
      }
      const url = input.url;
      return withEphemeralTab({
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        work: async (tab) => {
          const result = await tab.goto(
            url,
            navigationOptions(input, ctx.signal),
          );
          return run(tab, ensureNavigation(result));
        },
      });
    }
    return withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        restore: input.url === undefined,
        navigation: navigationOptions(input, ctx.signal),
      },
      async (session) => {
        const statusCode =
          input.url === undefined
            ? session.tab.lastResponse()?.status
            : ensureNavigation(
                await session.tab.goto(
                  input.url,
                  navigationOptions(input, ctx.signal),
                ),
              );
        return run(session.tab, statusCode);
      },
    );
  },
);

const screenshot = mutation(
  {
    description:
      "Take a PNG or JPEG screenshot. Returns an MCP image content block with url, mimeType, width, and height metadata. Give url without sessionId for a stateless screenshot, or give sessionId for a persisted tab.",
    annotations: { openWorldHint: true },
    input: object({
      url: urlSchema.optional(),
      sessionId: sessionIdSchema.optional(),
      tabId: tabIdSchema,
      type: string({
        description: '"png" (default) or "jpeg".',
      }).optional(),
      quality: number({
        description: "JPEG quality from 0 to 100. Defaults to 90.",
      }).optional(),
      fullPage: boolean({
        description: "Capture the full scrollable page.",
      }).optional(),
      clip: clipSchema.optional(),
      omitBackground: boolean().optional(),
      width: number().optional(),
      height: number().optional(),
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
    }),
    output: screenshotOutput,
  },
  async (ctx, input) => {
    const type = input.type ?? "png";
    if (type !== "png" && type !== "jpeg") {
      throw new Error(`invalid screenshot type "${type}"`);
    }
    if (
      input.quality !== undefined &&
      (!Number.isInteger(input.quality) ||
        input.quality < 0 ||
        input.quality > 100)
    ) {
      throw new Error("quality must be an integer from 0 to 100");
    }
    const shoot = async (
      tab: Parameters<typeof extractStructured>[0],
      profile: SessionProfile | undefined,
    ) => {
      const viewport = profile?.viewport ?? DEFAULT_VIEWPORT;
      const width = input.width ?? viewport.width;
      let height = input.height ?? viewport.height;
      let outputWidth = width;
      if (input.fullPage === true) {
        const content = tab.contentSize(0n);
        outputWidth = input.width ?? Math.max(content.width, width);
        height = input.height ?? Math.max(content.height, viewport.height);
      }
      const bytes = await tab.screenshot({
        width: outputWidth,
        height,
        ...(input.clip === undefined ? {} : { clip: input.clip }),
        format:
          type === "jpeg"
            ? {
                tag: "jpeg",
                ...(input.quality === undefined
                  ? {}
                  : { quality: input.quality }),
              }
            : { tag: "png" },
        omitBackground: input.omitBackground === true,
      });
      return screenshotResult({
        url: tab.url(),
        mimeType: type === "jpeg" ? "image/jpeg" : "image/png",
        width: outputWidth,
        height,
        bytes,
      });
    };
    if (input.sessionId === undefined) {
      if (input.url === undefined) {
        throw new Error("screenshot needs url when sessionId is omitted");
      }
      const url = input.url;
      return withEphemeralTab({
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        work: async (tab) => {
          const result = await tab.goto(
            url,
            navigationOptions(input, ctx.signal),
          );
          ensureNavigation(result);
          return shoot(tab, undefined);
        },
      });
    }
    requireSession(ctx.sql, input.sessionId);
    const profile = getSession(ctx.sql, input.sessionId)?.profile;
    return withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        restore: input.url === undefined,
        navigation: navigationOptions(input, ctx.signal),
      },
      async (session) => {
        if (input.url !== undefined) {
          ensureNavigation(
            await session.tab.goto(
              input.url,
              navigationOptions(input, ctx.signal),
            ),
          );
        }
        return shoot(session.tab, profile);
      },
    );
  },
);

const act = mutation(
  {
    description:
      "Run a batch of click, fill, select, check, uncheck, press, hover, scroll, upload, and waitFor actions on one hydrated tab. Stops on the first failure and returns a fresh snapshot.",
    annotations: { openWorldHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      snapshotId: string({
        description:
          "Snapshot the refs came from. Omit only when the stored tab snapshot is still current.",
      }).optional(),
      actions: array(json()),
      maxChars: maxCharsSchema,
      interactiveOnly: boolean().optional(),
    }),
    output: actOutput,
  },
  async (ctx, input) => {
    const actions: Action[] = parseActions(input.actions);
    return withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (requestUrl, init) => ctx.fetch(requestUrl, init),
        restore: true,
        navigation: {},
      },
      async (session) => {
        const storedSnapshot = loadSnapshotState(
          ctx.sql,
          input.sessionId,
          input.tabId,
        );
        const result = await runActions(session.tab, actions, {
          ...(input.snapshotId === undefined
            ? {}
            : { snapshotId: input.snapshotId }),
          ...(storedSnapshot === undefined ? {} : { storedSnapshot }),
        });
        const logs = session.drainLogs();
        const captured = captureSnapshot(session.tab, {
          sql: ctx.sql,
          sessionId: input.sessionId,
          tabId: input.tabId,
          ...(input.maxChars === undefined ? {} : { maxChars: input.maxChars }),
          ...(input.interactiveOnly === undefined
            ? {}
            : { interactiveOnly: input.interactiveOnly }),
        });
        const statusCode = session.tab.lastResponse()?.status;
        return {
          sessionId: input.sessionId,
          tabId: input.tabId,
          ok: result.ok,
          changed: result.changed,
          navigated: result.navigated,
          url: result.url,
          title: result.title,
          executed: result.executed,
          ...(result.haltedAt === undefined
            ? {}
            : { haltedAt: result.haltedAt }),
          ...(result.error === undefined ? {} : { error: result.error }),
          ...(result.code === undefined ? {} : { code: result.code }),
          snapshot: snapshotOutputOf(captured, statusCode),
          recentErrors: keepErrors(logs),
        };
      },
    );
  },
);

const evaluate = mutation(
  {
    description:
      "Evaluate JavaScript in a session tab. Optionally navigate to a URL first. Returns the raw evaluation result as text plus the navigation result and recent page errors.",
    annotations: { openWorldHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      url: urlSchema.optional(),
      script: string({
        description:
          "JavaScript source to evaluate in the page's main world. The result is returned as text.",
      }),
      evalTimeoutMs: number({
        description: "Evaluation budget in milliseconds. Defaults to 5000.",
      }).optional(),
      navigationTimeoutMs: number({
        description:
          "Navigation budget in milliseconds. Defaults to tinybrowser's 25000 ms.",
      }).optional(),
      waitUntil: waitUntilSchema,
    }),
    output: evalOutput,
  },
  async (ctx, input) =>
    withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (url, init) => ctx.fetch(url, init),
      },
      async (session) => {
        const navigation =
          input.url === undefined
            ? await session.tab.restoreTabState(
                session.storedState ?? emptyTabState,
                evalNavigationOptions(input, ctx.signal),
              )
            : await session.tab.goto(
                input.url,
                evalNavigationOptions(input, ctx.signal),
              );
        const page = evalPage(session.tab, input, navigation);
        const logs = session.drainLogs();
        return {
          sessionId: input.sessionId,
          tabId: input.tabId,
          url: session.tab.url(),
          ...page,
          recentErrors: keepErrors(logs),
        };
      },
    ),
);

const back = mutation(
  {
    description:
      "Move a session tab back through its persisted history, wait for the page, persist the new state, and return the page plus recent errors.",
    annotations: { openWorldHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
    }),
    output: navigationOutput,
  },
  async (ctx, input) => {
    requireSessionTab(ctx.sql, input.sessionId, input.tabId);
    return withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (url, init) => ctx.fetch(url, init),
      },
      async (session) => {
        const result = await session.tab.back(
          navigationOptions(input, ctx.signal),
        );
        const logs = session.drainLogs();
        return {
          ...pageOutput(
            input.sessionId,
            input.tabId,
            pageSnapshot(session.tab),
            result,
          ),
          ...(result.status === undefined ? {} : { statusCode: result.status }),
          recentErrors: keepErrors(logs),
        };
      },
    );
  },
);

const forward = mutation(
  {
    description:
      "Move a session tab forward through its persisted history, wait for the page, persist the new state, and return the page plus recent errors.",
    annotations: { openWorldHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      waitUntil: waitUntilSchema,
      timeoutMs: timeoutMsSchema,
      maxSteps: maxStepsSchema,
    }),
    output: navigationOutput,
  },
  async (ctx, input) => {
    requireSessionTab(ctx.sql, input.sessionId, input.tabId);
    return withSessionTab(
      ctx.sql,
      {
        sessionId: input.sessionId,
        tabId: input.tabId,
        fetch: (url, init) => ctx.fetch(url, init),
      },
      async (session) => {
        const result = await session.tab.forward(
          navigationOptions(input, ctx.signal),
        );
        const logs = session.drainLogs();
        return {
          ...pageOutput(
            input.sessionId,
            input.tabId,
            pageSnapshot(session.tab),
            result,
          ),
          ...(result.status === undefined ? {} : { statusCode: result.status }),
          recentErrors: keepErrors(logs),
        };
      },
    );
  },
);

const logs = mutation(
  {
    description:
      "Read persisted console, page-error, and network entries for a session tab. Supports filters, paging, and marking entries read.",
    annotations: { readOnlyHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      kind: string({
        description: '"console", "pageerror", or "network".',
      }).optional(),
      unreadOnly: boolean().optional(),
      markRead: boolean().optional(),
      pageSize: number().optional(),
      pageIndex: number().optional(),
    }),
    output: logsOutput,
  },
  async (ctx, input) => {
    requireSession(ctx.sql, input.sessionId);
    const kind = parseLogKind(input.kind);
    const page = readLogs(ctx.sql, input.sessionId, input.tabId, {
      ...(kind === undefined ? {} : { kind }),
      ...(input.unreadOnly === undefined
        ? {}
        : { unreadOnly: input.unreadOnly }),
      ...(input.markRead === undefined ? {} : { markRead: input.markRead }),
      ...(input.pageSize === undefined ? {} : { pageSize: input.pageSize }),
      ...(input.pageIndex === undefined ? {} : { pageIndex: input.pageIndex }),
    });
    return {
      entries: page.entries.map(logJson),
      total: page.total,
      pageIndex: page.pageIndex,
      pageSize: page.pageSize,
      hasMore: page.hasMore,
    };
  },
);

const more = query(
  {
    description:
      "Read the next chunk of a truncated Markdown, snapshot, or extracted-text artifact returned with a handle.",
    annotations: { readOnlyHint: true },
    input: object({
      handle: string({ minLength: 1 }),
      offset: number().optional(),
      limit: number().optional(),
    }),
    output: moreOutput,
  },
  async (ctx, input) => {
    const chunk = readArtifact(
      ctx.sql,
      input.handle,
      input.offset,
      input.limit,
    );
    if (chunk === undefined) {
      throw new Error(`artifact not found: ${input.handle}`);
    }
    return {
      handle: chunk.handle,
      kind: chunk.kind,
      chunk: chunk.chunk,
      offset: chunk.offset,
      ...(chunk.nextOffset === undefined
        ? {}
        : { nextOffset: chunk.nextOffset }),
      totalChars: chunk.totalChars,
      done: chunk.done,
    };
  },
);

const list = query(
  {
    description:
      "List persisted sessions with their profiles, tab counts, and cookie counts, ordered by most recently updated.",
    annotations: { readOnlyHint: true },
    input: object({ limit: number().optional() }),
    output: sessionsListOutput,
  },
  async (ctx, input) => ({
    sessions: listSessions(ctx.sql, input.limit).map((session) => ({
      sessionId: session.id,
      createdAt: session.createdAt,
      updatedAt: session.updatedAt,
      tabCount: session.tabCount,
      cookieCount: session.cookieCount,
      profile: session.profile,
    })),
  }),
);

const configure = mutation(
  {
    description:
      "Create or update a session profile: label, user agent, viewport, extra headers, blocked URL patterns, init scripts, and dialog policy.",
    annotations: { destructiveHint: false },
    input: object({
      sessionId: sessionIdSchema,
      label: string().optional(),
      userAgent: string().optional(),
      viewport: viewportSchema.optional(),
      extraHeaders: array(headerSchema).optional(),
      blockedUrls: array(string()).optional(),
      initScripts: array(string()).optional(),
      dialogPolicy: string({
        description: '"accept" or "dismiss".',
      }).optional(),
    }),
    output: sessionInfoOutput,
  },
  async (ctx, input) =>
    sessionInfoJson(
      configureSession(ctx.sql, input.sessionId, toProfile(input)),
    ),
);

const clone = mutation(
  {
    description:
      "Clone a session, including its profile and storage, into a target session id. Optionally copy tabs or overwrite an existing target.",
    annotations: { destructiveHint: true },
    input: object({
      sourceSessionId: sessionIdSchema,
      targetSessionId: sessionIdSchema,
      includeTabs: boolean().optional(),
      overwrite: boolean().optional(),
    }),
    output: sessionInfoOutput,
  },
  async (ctx, input) =>
    sessionInfoJson(
      cloneSession(ctx.sql, input.sourceSessionId, input.targetSessionId, {
        ...(input.includeTabs === undefined
          ? {}
          : { includeTabs: input.includeTabs }),
        ...(input.overwrite === undefined
          ? {}
          : { overwrite: input.overwrite }),
      }),
    ),
);

const get = query(
  {
    description:
      "Inspect a session without loading page contents: metadata, profile, cookie count, storage origins, and tab summaries.",
    annotations: { readOnlyHint: true },
    input: object({ sessionId: sessionIdSchema }),
    output: sessionInfoOutput,
  },
  async (ctx, input) => {
    const info = loadSessionInfo(ctx.sql, input.sessionId);
    if (info === undefined) {
      return {
        sessionId: input.sessionId,
        exists: false,
        cookieCount: 0,
        localStorageOrigins: [],
        indexedDbOrigins: [],
        localStorageEntryCount: 0,
        indexedDbEntryCount: 0,
        tabs: [],
        profile: {},
      };
    }
    return sessionInfoJson(info);
  },
);

const exportState = query(
  {
    description:
      "Export a Playwright-compatible storageState, the session profile, every persisted tab state, and the selected tab state when it exists.",
    annotations: { readOnlyHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
    }),
    output: exportStateOutput,
  },
  async (ctx, input) => {
    requireSession(ctx.sql, input.sessionId);
    const profile = getSession(ctx.sql, input.sessionId)?.profile ?? {};
    const storageState = loadStorageState(ctx.sql, input.sessionId);
    const tabState = loadTabState(ctx.sql, input.sessionId, input.tabId);
    const tabs = listTabs(ctx.sql, input.sessionId).flatMap((summary) => {
      const state = loadTabState(
        ctx.sql,
        input.sessionId,
        summary.tabId,
      );
      return state === undefined
        ? []
        : [{ tabId: summary.tabId, state }];
    });
    return {
      sessionId: input.sessionId,
      ...(tabState === undefined
        ? {}
        : { tabId: input.tabId, tabState }),
      storageState,
      profile,
      tabs,
    };
  },
);

const importState = mutation(
  {
    description:
      "Import a Playwright-compatible storageState, an optional profile, and optional tinybrowser tab states into a session. Creates the session when it does not exist.",
    annotations: { destructiveHint: true },
    input: object({
      sessionId: sessionIdSchema,
      tabId: tabIdSchema,
      userAgent: string({
        description: "User agent to store for the session.",
      }).optional(),
      storageState: storageStateSchema,
      tabState: tabStateSchema.optional(),
      tabs: array(tabStateEntrySchema).optional(),
      profile: profileSchema.optional(),
    }),
    output: importStateOutput,
  },
  async (ctx, input) => {
    const storageState = parseStorageState(input.storageState);
    const importedTabs: Array<{ tabId: string; state: TabState }> = [];
    if (input.tabs !== undefined) {
      for (const tab of input.tabs) {
        importedTabs.push({
          tabId: tab.tabId,
          state: parseTabState(tab.state),
        });
      }
    } else if (input.tabState !== undefined) {
      importedTabs.push({
        tabId: input.tabId,
        state: parseTabState(input.tabState),
      });
    }
    for (const tab of importedTabs) {
      if (tab.state.url.length === 0 && tab.state.history.length === 0) {
        throw new Error("tabState needs a url or at least one history entry");
      }
    }
    if (importedTabs.length === 0) {
      saveSessionState(ctx.sql, {
        sessionId: input.sessionId,
        storageState,
        ...(input.userAgent === undefined
          ? {}
          : { userAgent: input.userAgent }),
      });
    } else {
      for (const tab of importedTabs) {
        saveSessionState(ctx.sql, {
          sessionId: input.sessionId,
          storageState,
          tab,
          ...(input.userAgent === undefined
            ? {}
            : { userAgent: input.userAgent }),
        });
      }
    }
    if (input.profile !== undefined) {
      configureSession(ctx.sql, input.sessionId, toProfile(input.profile));
    }
    return {
      sessionId: input.sessionId,
      cookieCount: storageState.cookies.length,
      localStorageOrigins: storageState.origins.length,
      indexedDbOrigins: (storageState.indexedDB ?? []).length,
      ...(input.tabState === undefined && input.tabs === undefined
        ? {}
        : { tabId: input.tabId }),
    };
  },
);

const remove = mutation(
  {
    description:
      "Delete a session and every row it owns: cookies, localStorage, indexedDB, tabs, history, sessionStorage, snapshots, logs, and artifacts.",
    annotations: { destructiveHint: true },
    input: object({ sessionId: sessionIdSchema }),
    output: deleteSessionOutput,
  },
  async (ctx, input) => {
    const result = deleteSession(ctx.sql, input.sessionId);
    return {
      sessionId: input.sessionId,
      deleted: result.deleted,
      cookiesDeleted: result.cookies,
      localStorageDeleted: result.localStorage,
      indexedDbDeleted: result.indexedDb,
      tabsDeleted: result.tabs,
      historyDeleted: result.history,
      sessionStorageDeleted: result.sessionStorage,
      snapshotsDeleted: result.snapshots,
      logsDeleted: result.logs,
      artifactsDeleted: result.artifacts,
    };
  },
);

const browse = router(
  {
    read,
    snapshot,
    extract,
    screenshot,
    navigate,
    act,
    back,
    forward,
    eval: evaluate,
    logs,
    more,
  },
  {
    title: "Browse",
    description:
      "Read, snapshot, extract, screenshot, navigate, and act on real web pages with tinybrowser's headless engine.",
    instructions:
      "Workflow: read or snapshot first, then act, then verify with a fresh snapshot. Use browse.read or browse.extract with url and no sessionId for stateless one-shot reads. Use sessions.configure, browse.navigate, browse.snapshot, browse.act, browse.more, and browse.logs for stateful work. Refs from browse.snapshot are stable (role, name, nth) identities; pass the returned snapshotId to browse.act, and call browse.snapshot again after navigation or a stale_ref or stale_snapshot error. Every session call hydrates a fresh context from SQLite and persists cookies, localStorage, indexedDB, tab history, sessionStorage, logs, and snapshots before returning. Navigation runs through Executor's ctx.fetch, so private networks may be refused.",
  },
);

const sessions = router(
  {
    list,
    configure,
    clone,
    get,
    exportState,
    importState,
    delete: remove,
  },
  {
    title: "Sessions",
    description:
      "List, configure, clone, inspect, export, import, and delete persisted tinybrowser sessions and profiles.",
    instructions:
      "sessions.configure sets a profile (label, userAgent, viewport, extraHeaders, blockedUrls, initScripts, dialogPolicy) that every hydrated tab applies. sessions.list shows profiles and tab/cookie counts. storageState is Playwright-compatible; tabState is tinybrowser-specific and includes history and sessionStorage. Export before handing a session to another tool, and import to resume it later. sessions.delete cascades across every table the session owns.",
  },
);

export default defineApp(
  {},
  {
    tools: router(
      { browse, sessions },
      {
        title: "Tinybrowser",
        description:
          "Stateful and stateless headless browsing through tinybrowser's WebAssembly engine.",
        instructions:
          "Start stateless when one page answers the question: browse.read, browse.extract, browse.snapshot, or browse.screenshot with url and no sessionId. Move to sessions.configure and browse.navigate when cookies, localStorage, history, or multi-step interaction matter. The reliable interaction loop is browse.snapshot -> browse.act with the returned snapshotId -> browse.snapshot again to verify. browse.act stops on the first failure, reports the failure index, and tells you when refs are stale. Use browse.logs for console, page errors, and network entries, and browse.more to page any truncated text artifact.",
      },
    ),
  },
);
