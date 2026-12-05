// https://w3c.github.io/webdriver/#protocol
// https://w3c.github.io/webdriver-bidi/#transport

import { createServer } from "node:http";
import type { IncomingMessage, ServerResponse } from "node:http";
import type { AddressInfo, Socket } from "node:net";

import {
  WebSocketPeer,
  checkProtocolRequest,
  formatAuthority,
  isJsonContentType,
  readRequestBody,
  refuseJsonSocket,
  refuseTextSocket,
  refuseUpgrade,
  requestPath,
  resolveServeOptions,
  sendJson,
  sendText,
  switchingProtocols,
  validateUpgrade,
  webSocketAccept,
} from "./node-protocol.ts";
import type {
  ServeProtocolOptions,
  WebSocketPeerOptions,
} from "./node-protocol.ts";

export type {
  ServeProtocolOptions,
  WebSocketPeerOptions,
} from "./node-protocol.ts";

const NO_CACHE: Readonly<Record<string, string>> = {
  "Cache-Control": "no-cache",
};

export interface WebDriverHttpReply {
  readonly tag: "reply";
  readonly status: number;
  readonly body: unknown;
}

export interface WebDriverHttpPending {
  readonly tag: "pending";
  readonly requestId: string;
}

export type WebDriverHttpResult =
  | WebDriverHttpReply
  | WebDriverHttpPending;

export interface WebDriverHttpOutbound {
  readonly tag: "http";
  readonly requestId: string;
  readonly status: number;
  readonly body: unknown;
}

export interface WebDriverBidiOutbound {
  readonly tag: "bidi";
  readonly connectionId: string;
  readonly text: string;
}

export type WebDriverOutbound =
  | WebDriverHttpOutbound
  | WebDriverBidiOutbound;

export interface WebDriverCoreAdapter {
  handleHttp(method: string, path: string, body: string): WebDriverHttpResult;
  handleBidi(connectionId: string, text: string): void;
  openBidi(initialSession?: string): string;
  closeBidi(connectionId: string): void;
  hasSession(sessionId: string): boolean;
  shutdownRequested(): boolean;
  takeOutbound(): readonly WebDriverOutbound[];
  nextDeadline(): number | null;
  step(): void;
}

export interface WebDriverServerHandle {
  readonly url: string;
  readonly port: number;
  close(): Promise<void>;
}

type BidiRoute =
  | { readonly tag: "bidi"; readonly sessionId: string | undefined }
  | { readonly tag: "missing" };

function matchBidiRoute(path: string): BidiRoute {
  const segments = path.split("/").filter((segment) => segment.length > 0);
  if (segments.length === 1 && segments[0] === "session") {
    return { tag: "bidi", sessionId: undefined };
  }
  if (
    segments.length === 2 &&
    segments[0] === "session" &&
    segments[1] !== undefined
  ) {
    return { tag: "bidi", sessionId: segments[1] };
  }
  return { tag: "missing" };
}

function isBodyMethod(method: string): boolean {
  return method === "POST" || method === "PUT" || method === "PATCH";
}

export async function serveWebDriver(
  core: WebDriverCoreAdapter,
  options: ServeProtocolOptions = {},
): Promise<WebDriverServerHandle> {
  const resolved = resolveServeOptions(options);
  const peerOptions: WebSocketPeerOptions = {
    maxFrameBytes: resolved.maxFrameBytes,
    maxMessageBytes: resolved.maxMessageBytes,
  };
  const peers = new Map<string, WebSocketPeer>();
  const sockets = new Set<Socket>();
  const pending = new Map<string, ServerResponse>();
  let timer: ReturnType<typeof setTimeout> | null = null;
  let closing = false;
  let closePromise: Promise<void> | null = null;

  const flush = (): void => {
    for (const message of core.takeOutbound()) {
      if (message.tag === "http") {
        const response = pending.get(message.requestId);
        if (response !== undefined) {
          pending.delete(message.requestId);
          if (!response.writableEnded && !response.destroyed) {
            sendJson(
              response,
              message.status,
              message.body,
              NO_CACHE,
            );
          }
        }
        continue;
      }
      peers.get(message.connectionId)?.sendText(message.text);
    }
  };

  const schedule = (): void => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    if (closing) return;
    const deadline = core.nextDeadline();
    if (deadline === null || !Number.isFinite(deadline)) return;
    const delay = Math.max(
      0,
      Math.min(Math.trunc(deadline), 2_147_483_647),
    );
    timer = setTimeout(() => {
      timer = null;
      pump();
    }, delay);
    timer.unref();
  };

  const pump = (): void => {
    if (closing) return;
    core.step();
    flush();
    schedule();
    if (core.shutdownRequested()) void close();
  };

  const openPeer = (
    socket: Socket,
    head: Buffer,
    connectionId: string,
  ): void => {
    const peer = new WebSocketPeer(socket, peerOptions, {
      onText: (text) => {
        if (closing) return;
        core.handleBidi(connectionId, text);
        pump();
      },
      onClose: () => {
        peers.delete(connectionId);
        core.closeBidi(connectionId);
        schedule();
      },
    });
    peers.set(connectionId, peer);
    pump();
    peer.feed(head);
  };

  const upgradeBidi = (
    request: IncomingMessage,
    socket: Socket,
    head: Buffer,
    route: BidiRoute & { readonly tag: "bidi" },
  ): void => {
    if (
      route.sessionId !== undefined &&
      !core.hasSession(route.sessionId)
    ) {
      refuseJsonSocket(
        socket,
        404,
        {
          value: {
            error: "invalid session id",
            message: route.sessionId,
            stacktrace: "",
          },
        },
        NO_CACHE,
      );
      return;
    }
    const validation = validateUpgrade(request);
    if (validation.tag === "rejected") {
      refuseUpgrade(socket, validation.rejection);
      return;
    }
    const connectionId = core.openBidi(route.sessionId);
    socket.setNoDelay(true);
    socket.write(
      switchingProtocols(webSocketAccept(validation.key)),
      "utf8",
    );
    openPeer(socket, head, connectionId);
  };

  const handleRequest = async (
    request: IncomingMessage,
    response: ServerResponse,
  ): Promise<void> => {
    if (closing) {
      sendText(response, 503, "server closing", NO_CACHE);
      return;
    }
    const rejection = checkProtocolRequest(request);
    if (rejection !== null) {
      sendText(
        response,
        rejection.status,
        rejection.message,
        NO_CACHE,
      );
      return;
    }
    const method = request.method ?? "GET";
    if (
      isBodyMethod(method) &&
      request.headers["content-type"] !== undefined &&
      !isJsonContentType(request)
    ) {
      sendText(
        response,
        415,
        "Content-Type must be application/json",
        NO_CACHE,
      );
      return;
    }
    const path = requestPath(request);
    const read = await readRequestBody(request, resolved.maxBodyBytes);
    if (read.tag === "too-large") {
      sendText(response, 413, "request body too large", NO_CACHE);
      return;
    }
    if (read.tag === "error") {
      sendText(response, 400, "invalid request body", NO_CACHE);
      return;
    }
    const body = read.body;
    try {
      const result = core.handleHttp(method, path, body);
      if (result.tag === "reply") {
        sendJson(response, result.status, result.body, NO_CACHE);
      } else {
        const requestId = result.requestId;
        pending.set(requestId, response);
        response.once("close", () => {
          if (pending.get(requestId) === response) {
            pending.delete(requestId);
          }
        });
      }
      pump();
    } catch {
      if (!response.headersSent) {
        sendJson(
          response,
          500,
          {
            value: {
              error: "unknown error",
              message: "internal server error",
              stacktrace: "",
            },
          },
          NO_CACHE,
        );
      } else {
        response.destroy();
      }
    }
  };

  const server = createServer((request, response) => {
    handleRequest(request, response).catch(() => {
      if (!response.headersSent) {
        sendJson(
          response,
          500,
          {
            value: {
              error: "unknown error",
              message: "internal server error",
              stacktrace: "",
            },
          },
          NO_CACHE,
        );
      } else {
        response.destroy();
      }
    });
  });

  server.on("upgrade", (request, rawSocket, head) => {
    const socket = rawSocket as Socket;
    sockets.add(socket);
    socket.once("close", () => {
      sockets.delete(socket);
    });
    if (closing) {
      refuseTextSocket(socket, 503, "server closing", NO_CACHE);
      return;
    }
    const rejection = checkProtocolRequest(request);
    if (rejection !== null) {
      refuseTextSocket(
        socket,
        rejection.status,
        rejection.message,
        NO_CACHE,
      );
      return;
    }
    const route = matchBidiRoute(requestPath(request));
    if (route.tag === "missing") {
      refuseTextSocket(
        socket,
        404,
        "unknown WebDriver BiDi endpoint",
        NO_CACHE,
      );
      return;
    }
    try {
      upgradeBidi(request, socket, head, route);
    } catch {
      refuseTextSocket(socket, 500, "internal server error", NO_CACHE);
    }
  });

  await new Promise<void>((resolve, reject) => {
    const onError = (error: Error): void => {
      server.close();
      reject(error);
    };
    server.once("error", onError);
    server.listen(resolved.port, resolved.hostname, () => {
      server.off("error", onError);
      resolve();
    });
  });

  const address = server.address();
  if (address === null || typeof address === "string") {
    await new Promise<void>((resolve) => {
      server.close(() => resolve());
    });
    throw new Error("serveWebDriver failed to read the bound address");
  }
  const bound = address as AddressInfo;
  const authority = formatAuthority(bound.address, bound.port);

  const close = (): Promise<void> => {
    if (closePromise !== null) return closePromise;
    closing = true;
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    for (const peer of peers.values()) peer.terminate();
    peers.clear();
    for (const socket of sockets) socket.destroy();
    sockets.clear();
    for (const response of pending.values()) response.destroy();
    pending.clear();
    closePromise = new Promise<void>((resolve) => {
      server.close(() => resolve());
      server.closeAllConnections();
    });
    return closePromise;
  };

  return {
    url: `http://${authority}`,
    port: bound.port,
    close,
  };
}
