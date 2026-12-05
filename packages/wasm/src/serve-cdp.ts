// https://chromedevtools.github.io/devtools-protocol/
// https://www.rfc-editor.org/rfc/rfc6455#section-4.2.1

import { createServer } from "node:http";
import type { IncomingMessage, ServerResponse } from "node:http";
import type { AddressInfo, Socket } from "node:net";

import {
  WebSocketPeer,
  checkProtocolRequest,
  formatAuthority,
  normalizeRoutePath,
  refuseTextSocket,
  refuseUpgrade,
  requestPath,
  resolveServeOptions,
  sendJson,
  sendMethodNotAllowed,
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

export interface CdpOutboundMessage {
  readonly sessionId: string;
  readonly text: string;
}

export interface CdpCoreAdapter {
  openSession(target?: string): string | null;
  closeSession(sessionId: string): void;
  handleMessage(sessionId: string, text: string): void;
  takeOutbound(): readonly CdpOutboundMessage[];
  nextDeadline(): number | null;
  step(): void;
  httpVersion(webSocketHost: string): unknown;
  httpList(webSocketHost: string): readonly unknown[];
  httpProtocol(): unknown;
}

export interface CdpServerHandle {
  readonly url: string;
  readonly wsEndpoint: string;
  readonly port: number;
  close(): Promise<void>;
}

type CdpRoute =
  | { readonly tag: "version" }
  | { readonly tag: "list" }
  | { readonly tag: "protocol" }
  | { readonly tag: "browser" }
  | { readonly tag: "page"; readonly raw: string }
  | { readonly tag: "missing" };

function matchRoute(path: string): CdpRoute {
  if (path === "/json/version") return { tag: "version" };
  if (path === "/json" || path === "/json/list") return { tag: "list" };
  if (path === "/json/protocol") return { tag: "protocol" };
  if (path === "/devtools/browser") return { tag: "browser" };
  const page = "/devtools/page/";
  if (path.startsWith(page)) {
    return { tag: "page", raw: path.slice(page.length) };
  }
  return { tag: "missing" };
}

function isPageTarget(raw: string): boolean {
  if (!/^\+?[0-9]+$/.test(raw)) return false;
  const digits = raw.startsWith("+") ? raw.slice(1) : raw;
  if (digits.length > 20) return false;
  return BigInt(raw) <= 0xffff_ffff_ffff_ffffn;
}

function isGetOrHead(request: IncomingMessage): boolean {
  return request.method === "GET" || request.method === "HEAD";
}

export async function serveCdp(
  core: CdpCoreAdapter,
  options: ServeProtocolOptions = {},
): Promise<CdpServerHandle> {
  const resolved = resolveServeOptions(options);
  const peerOptions: WebSocketPeerOptions = {
    maxFrameBytes: resolved.maxFrameBytes,
    maxMessageBytes: resolved.maxMessageBytes,
  };
  const peers = new Map<string, WebSocketPeer>();
  const sockets = new Set<Socket>();
  let advertisedAuthority: string | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  let closing = false;
  let closePromise: Promise<void> | null = null;

  const advertisedHost = (): string => {
    if (advertisedAuthority === null) {
      throw new Error("server is not bound");
    }
    return advertisedAuthority;
  };

  const flush = (): void => {
    for (const message of core.takeOutbound()) {
      peers.get(message.sessionId)?.sendText(message.text);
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
  };

  const openPeer = (
    socket: Socket,
    head: Buffer,
    sessionId: string,
  ): void => {
    const peer = new WebSocketPeer(socket, peerOptions, {
      onText: (text) => {
        if (closing) return;
        core.handleMessage(sessionId, text);
        pump();
      },
      onClose: () => {
        peers.delete(sessionId);
        core.closeSession(sessionId);
        schedule();
      },
    });
    peers.set(sessionId, peer);
    pump();
    peer.feed(head);
  };

  const upgrade = (
    request: IncomingMessage,
    socket: Socket,
    head: Buffer,
    target: string | undefined,
  ): void => {
    let sessionId: string | null;
    try {
      sessionId = core.openSession(target);
    } catch {
      refuseTextSocket(socket, 500, "internal server error");
      return;
    }
    if (sessionId === null) {
      if (target === undefined) {
        refuseTextSocket(socket, 500, "session unavailable");
      } else {
        refuseTextSocket(socket, 404, "unknown page target");
      }
      return;
    }
    const validation = validateUpgrade(request);
    if (validation.tag === "rejected") {
      core.closeSession(sessionId);
      refuseUpgrade(socket, validation.rejection);
      return;
    }
    socket.setNoDelay(true);
    socket.write(
      switchingProtocols(webSocketAccept(validation.key)),
      "utf8",
    );
    openPeer(socket, head, sessionId);
  };

  const handleRequest = (
    request: IncomingMessage,
    response: ServerResponse,
  ): void => {
    try {
      if (closing) {
        sendText(response, 503, "server closing");
        return;
      }
      const rejection = checkProtocolRequest(request);
      if (rejection !== null) {
        sendText(response, rejection.status, rejection.message);
        return;
      }
      const route = matchRoute(normalizeRoutePath(requestPath(request)));
      switch (route.tag) {
        case "version":
          if (!isGetOrHead(request)) {
            sendMethodNotAllowed(response, "GET,HEAD");
            return;
          }
          sendJson(response, 200, core.httpVersion(advertisedHost()));
          return;
        case "list":
          if (!isGetOrHead(request)) {
            sendMethodNotAllowed(response, "GET,HEAD");
            return;
          }
          sendJson(response, 200, core.httpList(advertisedHost()));
          return;
        case "protocol":
          if (!isGetOrHead(request)) {
            sendMethodNotAllowed(response, "GET,HEAD");
            return;
          }
          sendJson(response, 200, core.httpProtocol());
          return;
        case "browser":
          sendText(response, 400, "not a websocket request");
          return;
        case "page": {
          if (!isPageTarget(route.raw)) {
            sendText(response, 400, "invalid page target");
            return;
          }
          const sessionId = core.openSession(route.raw);
          if (sessionId === null) {
            sendText(response, 404, "unknown page target");
            return;
          }
          core.closeSession(sessionId);
          sendText(response, 400, "not a websocket request");
          return;
        }
        case "missing":
          sendText(response, 404, "not found");
          return;
      }
    } catch {
      if (!response.headersSent) {
        sendText(response, 500, "internal server error");
      } else {
        response.destroy();
      }
    }
  };

  const server = createServer(handleRequest);

  server.on("upgrade", (request, rawSocket, head) => {
    const socket = rawSocket as Socket;
    sockets.add(socket);
    socket.once("close", () => {
      sockets.delete(socket);
    });
    try {
      const rejection = checkProtocolRequest(request);
      if (rejection !== null) {
        refuseTextSocket(socket, rejection.status, rejection.message);
        return;
      }
      const route = matchRoute(normalizeRoutePath(requestPath(request)));
      switch (route.tag) {
        case "browser":
          upgrade(request, socket, head, undefined);
          return;
        case "page":
          if (!isPageTarget(route.raw)) {
            refuseTextSocket(socket, 400, "invalid page target");
            return;
          }
          upgrade(request, socket, head, route.raw);
          return;
        case "version":
        case "list":
        case "protocol":
          refuseTextSocket(socket, 400, "not a websocket request");
          return;
        case "missing":
          refuseTextSocket(socket, 404, "not found");
          return;
      }
    } catch {
      socket.destroy();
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
    throw new Error("serveCdp failed to read the bound address");
  }
  const bound = address as AddressInfo;
  const authority = formatAuthority(bound.address, bound.port);
  advertisedAuthority = authority;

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
    closePromise = new Promise<void>((resolve) => {
      server.close(() => resolve());
      server.closeAllConnections();
    });
    return closePromise;
  };

  return {
    url: `http://${authority}`,
    wsEndpoint: `ws://${authority}/devtools/browser`,
    port: bound.port,
    close,
  };
}
