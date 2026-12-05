// https://www.rfc-editor.org/rfc/rfc6455
// https://w3c.github.io/webappsec-fetch-metadata/

import { createHash } from "node:crypto";
import type { IncomingMessage, ServerResponse } from "node:http";
import { isIP } from "node:net";
import type { Socket } from "node:net";

export const DEFAULT_HOSTNAME = "127.0.0.1";
export const DEFAULT_MAX_BODY_BYTES = 2 * 1024 * 1024;
export const DEFAULT_MAX_FRAME_BYTES = 1024 * 1024;
export const DEFAULT_MAX_MESSAGE_BYTES = 8 * 1024 * 1024;

export interface ServeProtocolOptions {
  readonly hostname?: string;
  readonly port?: number;
  readonly maxBodyBytes?: number;
  readonly maxFrameBytes?: number;
  readonly maxMessageBytes?: number;
}

export interface ResolvedServeOptions {
  readonly hostname: string;
  readonly port: number;
  readonly maxBodyBytes: number;
  readonly maxFrameBytes: number;
  readonly maxMessageBytes: number;
}

export function resolveServeOptions(
  options: ServeProtocolOptions = {},
): ResolvedServeOptions {
  const hostname = options.hostname ?? DEFAULT_HOSTNAME;
  if (hostname.length === 0) {
    throw new RangeError("hostname must not be empty");
  }
  const port = options.port ?? 0;
  if (!Number.isInteger(port) || port < 0 || port > 65535) {
    throw new RangeError("port must be an integer between 0 and 65535");
  }
  return {
    hostname,
    port,
    maxBodyBytes: positiveOption(
      options.maxBodyBytes,
      DEFAULT_MAX_BODY_BYTES,
      "maxBodyBytes",
    ),
    maxFrameBytes: positiveOption(
      options.maxFrameBytes,
      DEFAULT_MAX_FRAME_BYTES,
      "maxFrameBytes",
    ),
    maxMessageBytes: positiveOption(
      options.maxMessageBytes,
      DEFAULT_MAX_MESSAGE_BYTES,
      "maxMessageBytes",
    ),
  };
}

function positiveOption(
  value: number | undefined,
  fallback: number,
  name: string,
): number {
  if (value === undefined) return fallback;
  if (!Number.isSafeInteger(value) || value <= 0) {
    throw new RangeError(`${name} must be a positive integer`);
  }
  return value;
}

export function formatAuthority(host: string, port: number): string {
  return host.includes(":") ? `[${host}]:${port}` : `${host}:${port}`;
}

export function requestPath(request: IncomingMessage): string {
  const raw = request.url ?? "/";
  if (raw.startsWith("/")) return withoutQuery(raw);
  const scheme = raw.indexOf("://");
  if (scheme > 0) {
    const rest = raw.slice(scheme + 3);
    const slash = rest.indexOf("/");
    if (slash === -1) return "/";
    return withoutQuery(rest.slice(slash));
  }
  return withoutQuery(raw);
}

function withoutQuery(target: string): string {
  const query = target.indexOf("?");
  return query === -1 ? target : target.slice(0, query);
}

export function normalizeRoutePath(path: string): string {
  return path.length > 1 && path.endsWith("/") ? path.slice(0, -1) : path;
}

export function requestAuthority(
  request: IncomingMessage,
): string | undefined {
  const host = request.headers.host;
  if (host !== undefined) return Array.isArray(host) ? host[0] : host;
  const raw = request.url ?? "";
  if (raw.startsWith("/")) return undefined;
  const scheme = raw.indexOf("://");
  if (scheme <= 0) return undefined;
  const rest = raw.slice(scheme + 3);
  const end = rest.search(/[/?#]/);
  return end === -1 ? rest : rest.slice(0, end);
}

export function isLoopbackAuthority(authority: string): boolean {
  if (authority.length === 0) return false;
  if (authority.startsWith("[")) {
    const close = authority.indexOf("]");
    if (close === -1) return false;
    const host = authority.slice(1, close);
    const tail = authority.slice(close + 1);
    if (!isOptionalPort(tail)) return false;
    return isLoopbackIpv6(host);
  }
  const colon = authority.indexOf(":");
  const host = colon === -1 ? authority : authority.slice(0, colon);
  const port = colon === -1 ? undefined : authority.slice(colon + 1);
  if (port !== undefined && (port.length === 0 || !isDigits(port))) {
    return false;
  }
  return host.toLowerCase() === "localhost" || isLoopbackIpv4(host);
}

function isOptionalPort(tail: string): boolean {
  if (tail.length === 0) return true;
  if (!tail.startsWith(":")) return false;
  const port = tail.slice(1);
  return port.length > 0 && isDigits(port);
}

function isDigits(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    const code = value.charCodeAt(index);
    if (code < 0x30 || code > 0x39) return false;
  }
  return true;
}

function isLoopbackIpv4(host: string): boolean {
  if (isIP(host) !== 4) return false;
  const first = host.slice(0, host.indexOf("."));
  return Number(first) === 127;
}

function isLoopbackIpv6(host: string): boolean {
  if (isIP(host) !== 6) return false;
  try {
    return new URL(`http://[${host}]/`).hostname === "[::1]";
  } catch {
    return false;
  }
}

export interface ProtocolRejection {
  readonly status: 403;
  readonly message: string;
}

export function checkProtocolRequest(
  request: IncomingMessage,
): ProtocolRejection | null {
  const authority = requestAuthority(request);
  if (authority === undefined || !isLoopbackAuthority(authority)) {
    return {
      status: 403,
      message: "non-loopback Host header rejected",
    };
  }
  if (request.headers.origin !== undefined) {
    return { status: 403, message: "Origin header rejected" };
  }
  if (hasBrowserFetchMetadata(request)) {
    return { status: 403, message: "Sec-Fetch-* header rejected" };
  }
  return null;
}

function hasBrowserFetchMetadata(request: IncomingMessage): boolean {
  if (request.headers["sec-fetch-user"] !== undefined) return true;
  const site = headerValue(request, "sec-fetch-site");
  if (site !== undefined && site.trim() !== "none") return true;
  const mode = headerValue(request, "sec-fetch-mode");
  if (
    mode !== undefined &&
    mode.trim() !== "cors" &&
    mode.trim() !== "websocket"
  ) {
    return true;
  }
  const dest = headerValue(request, "sec-fetch-dest");
  if (dest !== undefined && dest.trim() !== "empty") return true;
  return false;
}

function headerValue(
  request: IncomingMessage,
  name: string,
): string | undefined {
  const value = request.headers[name];
  if (value === undefined) return undefined;
  return Array.isArray(value) ? value[0] : value;
}

export function isJsonContentType(request: IncomingMessage): boolean {
  const value = headerValue(request, "content-type");
  if (value === undefined) return false;
  const media = value.split(";")[0]?.trim();
  return media !== undefined && media.toLowerCase() === "application/json";
}

export function sendText(
  response: ServerResponse,
  status: number,
  message: string,
  headers?: Readonly<Record<string, string>>,
): void {
  const body = Buffer.from(message, "utf8");
  response.statusCode = status;
  response.setHeader("Content-Type", "text/plain; charset=utf-8");
  response.setHeader("Content-Length", body.length);
  if (headers !== undefined) {
    for (const [name, value] of Object.entries(headers)) {
      response.setHeader(name, value);
    }
  }
  response.end(body);
}

export function sendJson(
  response: ServerResponse,
  status: number,
  value: unknown,
  headers?: Readonly<Record<string, string>>,
): void {
  const body = Buffer.from(JSON.stringify(value) ?? "null", "utf8");
  response.statusCode = status;
  response.setHeader("Content-Type", "application/json; charset=utf-8");
  response.setHeader("Content-Length", body.length);
  if (headers !== undefined) {
    for (const [name, value] of Object.entries(headers)) {
      response.setHeader(name, value);
    }
  }
  response.end(body);
}

export function sendMethodNotAllowed(
  response: ServerResponse,
  allow: string,
): void {
  response.statusCode = 405;
  response.setHeader("Allow", allow);
  response.end();
}

export type BodyRead =
  | { readonly tag: "ok"; readonly body: string }
  | { readonly tag: "too-large" }
  | { readonly tag: "error" };

export function readRequestBody(
  request: IncomingMessage,
  limit: number,
): Promise<BodyRead> {
  return new Promise((resolve) => {
    const chunks: Buffer[] = [];
    let total = 0;
    let settled = false;
    const finish = (result: BodyRead): void => {
      if (settled) return;
      settled = true;
      request.off("data", onData);
      request.off("end", onEnd);
      request.off("error", onError);
      request.off("aborted", onAborted);
      resolve(result);
    };
    const onData = (chunk: Buffer): void => {
      total += chunk.length;
      if (total > limit) {
        finish({ tag: "too-large" });
        request.resume();
        return;
      }
      chunks.push(chunk);
    };
    const onEnd = (): void => {
      finish({ tag: "ok", body: Buffer.concat(chunks).toString("utf8") });
    };
    const onError = (): void => {
      finish({ tag: "error" });
    };
    const onAborted = (): void => {
      finish({ tag: "error" });
    };
    request.on("data", onData);
    request.on("end", onEnd);
    request.on("error", onError);
    request.on("aborted", onAborted);
  });
}

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const BASE64_KEY = /^[A-Za-z0-9+/]{22}==$/;

export function webSocketAccept(key: string): string {
  return createHash("sha1")
    .update(key, "utf8")
    .update(WS_GUID, "utf8")
    .digest("base64");
}

export interface UpgradeRejection {
  readonly status: 400 | 405 | 426;
  readonly message: string;
  readonly headers: Readonly<Record<string, string>>;
}

export type UpgradeValidation =
  | { readonly tag: "ok"; readonly key: string }
  | { readonly tag: "rejected"; readonly rejection: UpgradeRejection };

export function validateUpgrade(
  request: IncomingMessage,
): UpgradeValidation {
  if (request.httpVersion !== "1.1") {
    return rejected(426, "upgrade requires HTTP/1.1", {
      Upgrade: "websocket",
    });
  }
  if (request.method !== "GET") {
    return rejected(405, "websocket upgrade requires GET", {});
  }
  if (!headerTokens(request, "upgrade").includes("websocket")) {
    return rejected(400, "not a websocket request", {});
  }
  if (!headerTokens(request, "connection").includes("upgrade")) {
    return rejected(400, "not a websocket request", {});
  }
  if (headerValue(request, "sec-websocket-version") !== "13") {
    return rejected(426, "unsupported websocket version", {
      "Sec-WebSocket-Version": "13",
      Connection: "close",
    });
  }
  const key = headerValue(request, "sec-websocket-key")?.trim();
  if (key === undefined || !BASE64_KEY.test(key)) {
    return rejected(400, "invalid websocket key", {});
  }
  return { tag: "ok", key };
}

function rejected(
  status: UpgradeRejection["status"],
  message: string,
  headers: Readonly<Record<string, string>>,
): UpgradeValidation {
  return { tag: "rejected", rejection: { status, message, headers } };
}

function headerTokens(request: IncomingMessage, name: string): string[] {
  const value = request.headers[name];
  if (value === undefined) return [];
  const values = Array.isArray(value) ? value : [value];
  const tokens: string[] = [];
  for (const item of values) {
    for (const token of item.split(",")) {
      const trimmed = token.trim().toLowerCase();
      if (trimmed.length > 0) tokens.push(trimmed);
    }
  }
  return tokens;
}

export function switchingProtocols(accept: string): string {
  return [
    "HTTP/1.1 101 Switching Protocols",
    "Upgrade: websocket",
    "Connection: Upgrade",
    `Sec-WebSocket-Accept: ${accept}`,
    "",
    "",
  ].join("\r\n");
}

const STATUS_TEXT: Readonly<Record<number, string>> = {
  400: "Bad Request",
  403: "Forbidden",
  404: "Not Found",
  405: "Method Not Allowed",
  413: "Payload Too Large",
  415: "Unsupported Media Type",
  426: "Upgrade Required",
  500: "Internal Server Error",
};

export function refuseSocket(
  socket: Socket,
  status: number,
  contentType: string,
  body: string,
  headers?: Readonly<Record<string, string>>,
): void {
  const reason = STATUS_TEXT[status] ?? "Error";
  const payload = Buffer.from(body, "utf8");
  const responseHeaders: Record<string, string> = {
    "Content-Type": contentType,
    "Content-Length": String(payload.length),
    Connection: "close",
    ...headers,
  };
  const lines = [
    `HTTP/1.1 ${status} ${reason}`,
    ...Object.entries(responseHeaders).map(
      ([name, value]) => `${name}: ${value}`,
    ),
  ];
  socket.end(Buffer.concat([
    Buffer.from(`${lines.join("\r\n")}\r\n\r\n`, "utf8"),
    payload,
  ]));
}

export function refuseTextSocket(
  socket: Socket,
  status: number,
  message: string,
  headers?: Readonly<Record<string, string>>,
): void {
  refuseSocket(
    socket,
    status,
    "text/plain; charset=utf-8",
    message,
    headers,
  );
}

export function refuseJsonSocket(
  socket: Socket,
  status: number,
  value: unknown,
  headers?: Readonly<Record<string, string>>,
): void {
  refuseSocket(
    socket,
    status,
    "application/json; charset=utf-8",
    JSON.stringify(value) ?? "null",
    headers,
  );
}

export function refuseUpgrade(
  socket: Socket,
  rejection: UpgradeRejection,
): void {
  refuseTextSocket(
    socket,
    rejection.status,
    rejection.message,
    rejection.headers,
  );
}

const OPCODE_CONTINUATION = 0x0;
const OPCODE_TEXT = 0x1;
const OPCODE_BINARY = 0x2;
const OPCODE_CLOSE = 0x8;
const OPCODE_PING = 0x9;
const OPCODE_PONG = 0xa;

export interface WebSocketPeerOptions {
  readonly maxFrameBytes: number;
  readonly maxMessageBytes: number;
}

export interface WebSocketPeerHandlers {
  readonly onText: (text: string) => void;
  readonly onClose: () => void;
}

interface WebSocketFrame {
  readonly fin: boolean;
  readonly opcode: number;
  readonly payload: Buffer;
}

export class WebSocketPeer {
  readonly #socket: Socket;
  readonly #maxFrameBytes: number;
  readonly #maxMessageBytes: number;
  readonly #handlers: WebSocketPeerHandlers;
  #buffer: Buffer = Buffer.alloc(0);
  #fragments: Buffer[] = [];
  #fragmentOpcode: number | null = null;
  #fragmentBytes = 0;
  #closeSent = false;
  #finished = false;
  #notified = false;

  constructor(
    socket: Socket,
    options: WebSocketPeerOptions,
    handlers: WebSocketPeerHandlers,
  ) {
    this.#socket = socket;
    this.#maxFrameBytes = options.maxFrameBytes;
    this.#maxMessageBytes = options.maxMessageBytes;
    this.#handlers = handlers;
    socket.on("data", this.#onData);
    socket.on("close", this.#onSocketClose);
    socket.on("end", this.#onSocketClose);
    socket.on("error", this.#onSocketClose);
  }

  feed(chunk: Buffer): void {
    if (chunk.length > 0) this.#receive(chunk);
  }

  sendText(text: string): void {
    if (this.#finished || this.#closeSent) return;
    this.#writeFrame(OPCODE_TEXT, Buffer.from(text, "utf8"));
  }

  sendClose(code = 1000, reason = ""): void {
    if (this.#finished || this.#closeSent) return;
    this.#closeSent = true;
    this.#finished = true;
    this.#writeFrame(OPCODE_CLOSE, encodeClosePayload(code, reason));
    this.#socket.end();
    this.#notifyClose();
  }

  terminate(): void {
    if (this.#finished) {
      this.#socket.destroy();
      return;
    }
    this.#closeSent = true;
    this.#finished = true;
    const frame = encodeFrame(
      OPCODE_CLOSE,
      encodeClosePayload(1001, "server closing"),
    );
    this.#socket.end(frame);
    setTimeout(() => {
      this.#socket.destroy();
    }, 250).unref();
    this.#notifyClose();
  }

  readonly #onData = (chunk: Buffer): void => {
    this.#receive(chunk);
  };

  readonly #onSocketClose = (): void => {
    this.#finished = true;
    this.#notifyClose();
  };

  #notifyClose(): void {
    if (this.#notified) return;
    this.#notified = true;
    this.#handlers.onClose();
  }

  #receive(chunk: Buffer): void {
    if (this.#finished) return;
    this.#buffer =
      this.#buffer.length === 0 ? chunk : Buffer.concat([this.#buffer, chunk]);
    while (!this.#finished) {
      const frame = this.#parseFrame();
      if (frame === null) return;
      this.#handleFrame(frame);
    }
  }

  #parseFrame(): WebSocketFrame | null {
    const buffer = this.#buffer;
    if (buffer.length < 2) return null;
    const first = buffer.readUInt8(0);
    const second = buffer.readUInt8(1);
    const fin = (first & 0x80) !== 0;
    const rsv = first & 0x70;
    const opcode = first & 0x0f;
    const masked = (second & 0x80) !== 0;
    const lengthCode = second & 0x7f;
    let length = lengthCode;
    let offset = 2;
    if (lengthCode === 126) {
      if (buffer.length < 4) return null;
      length = buffer.readUInt16BE(2);
      offset = 4;
    } else if (lengthCode === 127) {
      if (buffer.length < 10) return null;
      const high = buffer.readUInt32BE(2);
      if ((high & 0x80000000) !== 0) {
        this.#fail(1002);
        return null;
      }
      const lengthBig = (BigInt(high) << 32n) | BigInt(buffer.readUInt32BE(6));
      if (lengthBig > BigInt(Number.MAX_SAFE_INTEGER)) {
        this.#fail(1009);
        return null;
      }
      length = Number(lengthBig);
      offset = 10;
    }
    if (rsv !== 0) {
      this.#fail(1002);
      return null;
    }
    if (!masked) {
      this.#fail(1002);
      return null;
    }
    if (length > this.#maxFrameBytes) {
      this.#fail(1009);
      return null;
    }
    offset += 4;
    if (buffer.length < offset + length) return null;
    const mask = buffer.subarray(offset - 4, offset);
    const payload = Buffer.allocUnsafe(length);
    for (let index = 0; index < length; index += 1) {
      payload.writeUInt8(
        buffer.readUInt8(offset + index) ^ mask.readUInt8(index & 3),
        index,
      );
    }
    this.#buffer = buffer.subarray(offset + length);
    return { fin, opcode, payload };
  }

  #handleFrame(frame: WebSocketFrame): void {
    const { fin, opcode, payload } = frame;
    if (opcode >= 0x8) {
      if (!fin || payload.length > 125) {
        this.#fail(1002);
        return;
      }
      if (opcode === OPCODE_CLOSE) {
        this.#handleClose(payload);
        return;
      }
      if (opcode === OPCODE_PING) {
        if (!this.#closeSent) this.#writeFrame(OPCODE_PONG, payload);
        return;
      }
      if (opcode === OPCODE_PONG) return;
      this.#fail(1002);
      return;
    }
    if (opcode === OPCODE_TEXT || opcode === OPCODE_BINARY) {
      if (this.#fragmentOpcode !== null) {
        this.#fail(1002);
        return;
      }
      if (!fin) {
        this.#fragmentOpcode = opcode;
        this.#fragments = [payload];
        this.#fragmentBytes = payload.length;
        if (this.#fragmentBytes > this.#maxMessageBytes) this.#fail(1009);
        return;
      }
      this.#deliver(opcode, [payload]);
      return;
    }
    if (opcode === OPCODE_CONTINUATION) {
      if (this.#fragmentOpcode === null) {
        this.#fail(1002);
        return;
      }
      this.#fragmentBytes += payload.length;
      if (this.#fragmentBytes > this.#maxMessageBytes) {
        this.#fail(1009);
        return;
      }
      this.#fragments.push(payload);
      if (!fin) return;
      const fragmentOpcode = this.#fragmentOpcode;
      const fragments = this.#fragments;
      this.#fragmentOpcode = null;
      this.#fragments = [];
      this.#fragmentBytes = 0;
      this.#deliver(fragmentOpcode, fragments);
      return;
    }
    this.#fail(1002);
  }

  #deliver(opcode: number, parts: readonly Buffer[]): void {
    if (opcode === OPCODE_BINARY) return;
    const only = parts.length === 1 ? parts[0] : undefined;
    const payload = only !== undefined ? only : Buffer.concat(parts);
    let text: string;
    try {
      text = new TextDecoder("utf-8", {
        fatal: true,
        ignoreBOM: true,
      }).decode(payload);
    } catch {
      this.#fail(1007);
      return;
    }
    this.#handlers.onText(text);
  }

  #handleClose(payload: Buffer): void {
    if (payload.length === 1) {
      this.#fail(1002);
      return;
    }
    if (payload.length >= 2) {
      const code = payload.readUInt16BE(0);
      if (!isValidCloseCode(code)) {
        this.#fail(1002);
        return;
      }
      const reason = payload.subarray(2);
      try {
        new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(
          reason,
        );
      } catch {
        this.#fail(1007);
        return;
      }
      if (!this.#closeSent) {
        this.#closeSent = true;
        this.#writeFrame(OPCODE_CLOSE, payload);
      }
    } else if (!this.#closeSent) {
      this.#closeSent = true;
      this.#writeFrame(OPCODE_CLOSE, Buffer.alloc(0));
    }
    this.#finished = true;
    this.#socket.end();
    this.#notifyClose();
  }

  #fail(code: number): void {
    if (this.#finished) return;
    this.#finished = true;
    this.#closeSent = true;
    this.#writeFrame(OPCODE_CLOSE, encodeClosePayload(code, ""));
    this.#socket.end();
    this.#notifyClose();
  }

  #writeFrame(opcode: number, payload: Buffer): void {
    this.#socket.write(encodeFrame(opcode, payload));
  }
}

function isValidCloseCode(code: number): boolean {
  return (
    (code >= 1000 && code <= 1003) ||
    (code >= 1007 && code <= 1014) ||
    (code >= 3000 && code <= 4999)
  );
}

function encodeClosePayload(code: number, reason: string): Buffer {
  const text = Buffer.from(reason, "utf8");
  const payload = Buffer.allocUnsafe(2 + Math.min(text.length, 123));
  payload.writeUInt16BE(code, 0);
  text.copy(payload, 2, 0, payload.length - 2);
  return payload;
}

function encodeFrame(opcode: number, payload: Buffer): Buffer {
  const length = payload.length;
  let header: Buffer;
  if (length < 126) {
    header = Buffer.allocUnsafe(2);
    header.writeUInt8(0x80 | opcode, 0);
    header.writeUInt8(length, 1);
  } else if (length <= 0xffff) {
    header = Buffer.allocUnsafe(4);
    header.writeUInt8(0x80 | opcode, 0);
    header.writeUInt8(126, 1);
    header.writeUInt16BE(length, 2);
  } else {
    header = Buffer.allocUnsafe(10);
    header.writeUInt8(0x80 | opcode, 0);
    header.writeUInt8(127, 1);
    header.writeBigUInt64BE(BigInt(length), 2);
  }
  return Buffer.concat([header, payload]);
}
