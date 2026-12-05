import { readFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { createFetchTransport } from "./transport.js";
import type {
  FetchLike,
  FetchTransportOptions,
  Transport,
} from "./transport.js";
import type { CoreModuleLoader } from "./types.js";
import { createMinimalWasi } from "./wasi.js";
import type { MinimalWasiOptions, WasiImports } from "./wasi.js";

export async function loadNodeWasmModule(
  source: string | URL,
): Promise<WebAssembly.Module> {
  const path = toFilePath(source);
  return WebAssembly.compile(await readFile(path));
}

export function createNodeModuleLoader(
  coreWasmPath: string | URL,
): CoreModuleLoader {
  const directory = dirname(toFilePath(coreWasmPath));
  return (name) => loadNodeWasmModule(join(directory, name));
}

function toFilePath(source: string | URL): string {
  if (source instanceof URL) return fileURLToPath(source);
  if (source.startsWith("file:")) return fileURLToPath(source);
  return source;
}

export function createNodeWasi(
  options: MinimalWasiOptions = {},
): WasiImports {
  return createMinimalWasi({
    onStdout: (text) => {
      process.stdout.write(text);
    },
    onStderr: (text) => {
      process.stderr.write(text);
    },
    ...options,
  });
}

export interface NodeTransportOptions
  extends Omit<FetchTransportOptions, "fetch"> {
  fetch?: FetchLike;
}

export function createNodeTransport(
  options: NodeTransportOptions = {},
): Transport {
  const { fetch: fetchImpl, ...rest } = options;
  const selected = fetchImpl ?? globalThis.fetch;
  if (typeof selected !== "function") {
    throw new TypeError(
      "createNodeTransport requires options.fetch or a global fetch",
    );
  }
  return createFetchTransport({ ...rest, fetch: selected });
}

export { serveCdp } from "./serve-cdp.ts";
export type {
  CdpCoreAdapter,
  CdpOutboundMessage,
  CdpServerHandle,
} from "./serve-cdp.ts";
export { serveWebDriver } from "./serve-webdriver.ts";
export type {
  WebDriverBidiOutbound,
  WebDriverCoreAdapter,
  WebDriverHttpOutbound,
  WebDriverHttpPending,
  WebDriverHttpReply,
  WebDriverHttpResult,
  WebDriverOutbound,
  WebDriverServerHandle,
} from "./serve-webdriver.ts";
export type {
  BodyRead,
  ProtocolRejection,
  ResolvedServeOptions,
  ServeProtocolOptions,
  UpgradeRejection,
  UpgradeValidation,
  WebSocketPeerHandlers,
  WebSocketPeerOptions,
} from "./node-protocol.ts";
