import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { request as httpRequest } from "node:http";
import net from "node:net";
import { describe, test } from "node:test";

import {
  isLoopbackAuthority,
  webSocketAccept,
} from "../src/node-protocol.ts";
import { serveCdp } from "../src/serve-cdp.ts";
import { serveWebDriver } from "../src/serve-webdriver.ts";

function httpCall(base, path, options = {}) {
  const url = new URL(path, base);
  const method = options.method ?? "GET";
  const headers = options.headers ?? {};
  return new Promise((resolve, reject) => {
    const request = httpRequest(
      {
        hostname: url.hostname,
        port: Number(url.port),
        path: `${url.pathname}${url.search}`,
        method,
        headers,
      },
      (response) => {
        const chunks = [];
        response.on("data", (chunk) => chunks.push(chunk));
        response.on("end", () => {
          resolve({
            status: response.statusCode,
            headers: response.headers,
            body: Buffer.concat(chunks).toString("utf8"),
          });
        });
      },
    );
    request.on("error", reject);
    if (options.body !== undefined) request.write(options.body);
    request.end();
  });
}

function parseHeaders(head) {
  const result = {};
  for (const line of head.split("\r\n").slice(1)) {
    const colon = line.indexOf(":");
    if (colon === -1) continue;
    result[line.slice(0, colon).trim().toLowerCase()] = line
      .slice(colon + 1)
      .trim();
  }
  return result;
}

function readHttpHead(socket) {
  return new Promise((resolve, reject) => {
    let buffer = Buffer.alloc(0);
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error("timed out reading the HTTP response head"));
    }, 3000);
    const onData = (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      const end = buffer.indexOf("\r\n\r\n");
      if (end === -1) return;
      cleanup();
      resolve({
        head: buffer.subarray(0, end).toString("utf8"),
        rest: buffer.subarray(end + 4),
      });
    };
    const onEnd = () => {
      cleanup();
      reject(new Error("socket ended before the HTTP response head"));
    };
    const onError = (error) => {
      cleanup();
      reject(error);
    };
    const cleanup = () => {
      clearTimeout(timer);
      socket.off("data", onData);
      socket.off("end", onEnd);
      socket.off("error", onError);
    };
    socket.on("data", onData);
    socket.on("end", onEnd);
    socket.on("error", onError);
  });
}

function readHttpBody(socket, headers, rest) {
  const length = Number(headers["content-length"] ?? "0");
  let buffer = rest;
  if (buffer.length >= length) {
    return Promise.resolve(buffer.subarray(0, length));
  }
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => {
      cleanup();
      reject(new Error("timed out reading the HTTP response body"));
    }, 3000);
    const onData = (chunk) => {
      buffer = Buffer.concat([buffer, chunk]);
      if (buffer.length >= length) {
        cleanup();
        resolve(buffer.subarray(0, length));
      }
    };
    const onEnd = () => {
      cleanup();
      resolve(buffer);
    };
    const onError = (error) => {
      cleanup();
      reject(error);
    };
    const cleanup = () => {
      clearTimeout(timer);
      socket.off("data", onData);
      socket.off("end", onEnd);
      socket.off("error", onError);
    };
    socket.on("data", onData);
    socket.on("end", onEnd);
    socket.on("error", onError);
  });
}

class WsClient {
  #socket;
  #buffer;
  #frames = [];
  #waiters = [];
  #closed = false;

  constructor(socket, rest) {
    this.#socket = socket;
    this.#buffer = rest;
    socket.on("data", (chunk) => {
      this.#buffer = Buffer.concat([this.#buffer, chunk]);
      this.#parse();
    });
    socket.on("close", () => {
      this.#closed = true;
      for (const waiter of this.#waiters.splice(0)) {
        waiter.reject(new Error("websocket closed"));
      }
    });
    socket.on("error", () => {
      this.#closed = true;
    });
    this.#parse();
  }

  static async connect(endpoint, options = {}) {
    const url = new URL(endpoint);
    const headers = options.headers ?? {};
    const socket = net.connect(Number(url.port), url.hostname);
    await new Promise((resolve, reject) => {
      socket.once("connect", resolve);
      socket.once("error", reject);
    });
    const key = randomBytes(16).toString("base64");
    const requestHeaders = {
      host: headers.host ?? url.host,
      upgrade: "websocket",
      connection: "Upgrade",
      "sec-websocket-key": key,
      "sec-websocket-version": "13",
    };
    for (const [name, value] of Object.entries(headers)) {
      requestHeaders[name.toLowerCase()] = value;
    }
    const lines = [
      `GET ${url.pathname} HTTP/1.1`,
      ...Object.entries(requestHeaders).map(
        ([name, value]) => `${name}: ${value}`,
      ),
      "",
      "",
    ];
    socket.write(lines.join("\r\n"));
    const { head, rest } = await readHttpHead(socket);
    const status = Number(head.split(" ")[1]);
    const parsed = parseHeaders(head);
    if (status !== 101) {
      const body = await readHttpBody(socket, parsed, rest);
      socket.destroy();
      return { status, headers: parsed, body: body.toString("utf8") };
    }
    return {
      status,
      headers: parsed,
      body: "",
      key,
      client: new WsClient(socket, rest),
    };
  }

  sendFrame(opcode, payload, options = {}) {
    const data = Buffer.from(payload);
    const fin = options.fin ?? true;
    const mask = randomBytes(4);
    const first = (fin ? 0x80 : 0) | (opcode & 0x0f);
    let header;
    if (data.length < 126) {
      header = Buffer.from([first, 0x80 | data.length]);
    } else if (data.length <= 0xffff) {
      header = Buffer.alloc(4);
      header.writeUInt8(first, 0);
      header.writeUInt8(0x80 | 126, 1);
      header.writeUInt16BE(data.length, 2);
    } else {
      header = Buffer.alloc(10);
      header.writeUInt8(first, 0);
      header.writeUInt8(0x80 | 127, 1);
      header.writeBigUInt64BE(BigInt(data.length), 2);
    }
    const masked = Buffer.alloc(data.length);
    for (let index = 0; index < data.length; index += 1) {
      masked.writeUInt8(data.readUInt8(index) ^ mask.readUInt8(index & 3), index);
    }
    this.#socket.write(Buffer.concat([header, mask, masked]));
  }

  sendDeclaredFrame(opcode, length) {
    const mask = randomBytes(4);
    let header;
    if (length < 126) {
      header = Buffer.from([0x80 | opcode, 0x80 | length]);
    } else if (length <= 0xffff) {
      header = Buffer.alloc(4);
      header.writeUInt8(0x80 | opcode, 0);
      header.writeUInt8(0x80 | 126, 1);
      header.writeUInt16BE(length, 2);
    } else {
      header = Buffer.alloc(10);
      header.writeUInt8(0x80 | opcode, 0);
      header.writeUInt8(0x80 | 127, 1);
      header.writeBigUInt64BE(BigInt(length), 2);
    }
    this.#socket.write(Buffer.concat([header, mask]));
  }

  sendText(text) {
    this.sendFrame(0x1, Buffer.from(text, "utf8"));
  }

  sendClose(code = 1000) {
    const payload = Buffer.alloc(2);
    payload.writeUInt16BE(code, 0);
    this.sendFrame(0x8, payload);
  }

  nextFrame(timeoutMs = 3000) {
    if (this.#frames.length > 0) {
      return Promise.resolve(this.#frames.shift());
    }
    if (this.#closed) {
      return Promise.reject(new Error("websocket closed"));
    }
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const index = this.#waiters.indexOf(waiter);
        if (index >= 0) this.#waiters.splice(index, 1);
        reject(new Error("timed out waiting for a websocket frame"));
      }, timeoutMs);
      const waiter = {
        resolve: (frame) => {
          clearTimeout(timer);
          resolve(frame);
        },
        reject: (error) => {
          clearTimeout(timer);
          reject(error);
        },
      };
      this.#waiters.push(waiter);
    });
  }

  async nextText(timeoutMs = 3000) {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        throw new Error("timed out waiting for a websocket text frame");
      }
      const frame = await this.nextFrame(remaining);
      if (frame.opcode === 0x1) {
        return frame.payload.toString("utf8");
      }
      if (frame.opcode === 0x8) {
        throw new Error("websocket closed before a text frame arrived");
      }
    }
  }

  destroy() {
    this.#socket.destroy();
  }

  #parse() {
    while (this.#buffer.length >= 2) {
      const first = this.#buffer.readUInt8(0);
      const second = this.#buffer.readUInt8(1);
      const masked = (second & 0x80) !== 0;
      let length = second & 0x7f;
      let offset = 2;
      if (length === 126) {
        if (this.#buffer.length < 4) return;
        length = this.#buffer.readUInt16BE(2);
        offset = 4;
      } else if (length === 127) {
        if (this.#buffer.length < 10) return;
        length = Number(this.#buffer.readBigUInt64BE(2));
        offset = 10;
      }
      if (masked) offset += 4;
      if (this.#buffer.length < offset + length) return;
      const payload = Buffer.from(
        this.#buffer.subarray(offset, offset + length),
      );
      this.#buffer = this.#buffer.subarray(offset + length);
      const frame = {
        fin: (first & 0x80) !== 0,
        opcode: first & 0x0f,
        payload,
      };
      const waiter = this.#waiters.shift();
      if (waiter !== undefined) {
        waiter.resolve(frame);
      } else {
        this.#frames.push(frame);
      }
    }
  }
}

function createFakeCdpCore() {
  const sessions = new Set();
  const outbound = [];
  let armed = false;
  return {
    sessions,
    openSession(target) {
      if (target === "404") return null;
      const sessionId = target === undefined ? "browser" : `page-${target}`;
      sessions.add(sessionId);
      return sessionId;
    },
    closeSession(sessionId) {
      sessions.delete(sessionId);
    },
    handleMessage(sessionId, text) {
      const message = JSON.parse(text);
      outbound.push({
        sessionId,
        text: JSON.stringify({
          id: message.id,
          result: { method: message.method },
        }),
      });
      if (message.method === "Test.arm") armed = true;
    },
    takeOutbound() {
      return outbound.splice(0);
    },
    nextDeadline() {
      return armed ? 5 : null;
    },
    step() {
      if (!armed) return;
      armed = false;
      for (const sessionId of sessions) {
        outbound.push({
          sessionId,
          text: JSON.stringify({ method: "Test.fired" }),
        });
      }
    },
    httpVersion(host) {
      return {
        Browser: "TinyBrowser/Test",
        "Protocol-Version": "1.3",
        webSocketDebuggerUrl: `ws://${host}/devtools/browser`,
      };
    },
    httpList(host) {
      return [
        {
          id: "7",
          type: "page",
          url: "about:blank",
          webSocketDebuggerUrl: `ws://${host}/devtools/page/7`,
        },
      ];
    },
    httpProtocol() {
      return { version: { major: "1", minor: "3" } };
    },
  };
}

async function withCdp(options, run) {
  const handle = await serveCdp(createFakeCdpCore(), options);
  try {
    return await run(handle);
  } finally {
    await handle.close();
  }
}

function createFakeWebDriverCore() {
  const outbound = [];
  const bidi = new Map();
  let bidiSequence = 0;
  let pendingUrl = false;
  let steps = 0;
  let publish = false;
  return {
    bidi,
    handleHttp(method, path, body) {
      if (method === "POST" && path === "/session") {
        return {
          tag: "reply",
          status: 200,
          body: { value: { sessionId: "s1", capabilities: {} } },
        };
      }
      if (method === "POST" && path === "/session/s1/url") {
        if (!body.includes("pending")) {
          return { tag: "reply", status: 200, body: { value: null } };
        }
        pendingUrl = true;
        steps = 0;
        return { tag: "pending", requestId: "url-1" };
      }
      return {
        tag: "reply",
        status: 404,
        body: {
          value: {
            error: "unknown command",
            message: path,
            stacktrace: "",
          },
        },
      };
    },
    handleBidi(connectionId, text) {
      const message = JSON.parse(text);
      if (message.method === "session.publish") {
        publish = true;
        outbound.push({
          tag: "bidi",
          connectionId,
          text: JSON.stringify({ id: message.id, result: {} }),
        });
        return;
      }
      outbound.push({
        tag: "bidi",
        connectionId,
        text: JSON.stringify({ id: message.id, result: { ready: true } }),
      });
    },
    openBidi(initialSession) {
      bidiSequence += 1;
      const connectionId = `bidi-${bidiSequence}`;
      bidi.set(connectionId, initialSession);
      return connectionId;
    },
    closeBidi(connectionId) {
      bidi.delete(connectionId);
    },
    hasSession(sessionId) {
      return sessionId === "s1";
    },
    shutdownRequested() {
      return false;
    },
    takeOutbound() {
      return outbound.splice(0);
    },
    nextDeadline() {
      return pendingUrl || publish ? 5 : null;
    },
    step() {
      if (pendingUrl) {
        steps += 1;
        if (steps >= 2) {
          pendingUrl = false;
          outbound.push({
            tag: "http",
            requestId: "url-1",
            status: 200,
            body: { value: null },
          });
        }
        return;
      }
      if (publish) {
        publish = false;
        for (const connectionId of bidi.keys()) {
          outbound.push({
            tag: "bidi",
            connectionId,
            text: JSON.stringify({
              method: "session.subscribed",
              params: {},
            }),
          });
        }
      }
    },
  };
}

async function withWebDriver(options, run) {
  const handle = await serveWebDriver(createFakeWebDriverCore(), options);
  try {
    return await run(handle);
  } finally {
    await handle.close();
  }
}

describe("node protocol guards", () => {
  test("accepts loopback authorities and rejects rebinding authorities", () => {
    for (const authority of [
      "127.0.0.1",
      "127.0.0.1:9333",
      "127.255.0.9:1",
      "localhost",
      "LOCALHOST:80",
      "[::1]",
      "[0:0:0:0:0:0:0:1]:80",
    ]) {
      assert.equal(isLoopbackAuthority(authority), true, authority);
    }
    for (const authority of [
      "",
      "evil.example",
      "127.0.0.1.evil.example",
      "localhost.evil.example",
      "127.0.0.1:",
      "127.0.0.1:abc",
      "127.0.0.2.evil:80",
      "192.168.1.1",
      "[::2]",
      "[::1]x",
      "[::1]:",
      "[::1]:abc",
      "::1",
    ]) {
      assert.equal(isLoopbackAuthority(authority), false, authority);
    }
  });

  test("computes the RFC 6455 accept key", () => {
    assert.equal(
      webSocketAccept("dGhlIHNhbXBsZSBub25jZQ=="),
      "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=",
    );
  });
});

describe("serveCdp", () => {
  test("serves version, list, and protocol over HTTP", async () => {
    await withCdp({}, async (handle) => {
      const versionResponse = await fetch(`${handle.url}/json/version`);
      assert.equal(versionResponse.status, 200);
      const version = await versionResponse.json();
      assert.equal(version.Browser, "TinyBrowser/Test");
      assert.equal(version["Protocol-Version"], "1.3");
      assert.equal(version.webSocketDebuggerUrl, handle.wsEndpoint);
      assert.match(
        handle.wsEndpoint,
        /^ws:\/\/127\.0\.0\.1:\d+\/devtools\/browser$/,
      );

      const slash = await httpCall(handle.url, "/json/version/");
      assert.equal(slash.status, 200);

      const list = await (
        await fetch(`${handle.url}/json/list`)
      ).json();
      assert.equal(list.length, 1);
      assert.equal(list[0].webSocketDebuggerUrl, `${handle.wsEndpoint.replace(
        "/devtools/browser",
        "/devtools/page/7",
      )}`);

      const alias = await (
        await fetch(`${handle.url}/json`)
      ).json();
      assert.deepEqual(alias, list);

      const protocol = await httpCall(handle.url, "/json/protocol");
      assert.equal(protocol.status, 200);
      assert.deepEqual(JSON.parse(protocol.body), {
        version: { major: "1", minor: "3" },
      });

      const missing = await httpCall(handle.url, "/missing");
      assert.equal(missing.status, 404);

      const notAllowed = await httpCall(handle.url, "/json/version", {
        method: "POST",
      });
      assert.equal(notAllowed.status, 405);
      assert.equal(notAllowed.headers.allow, "GET,HEAD");
    });
  });

  test("rejects non-loopback Host on HTTP and WebSocket upgrades", async () => {
    await withCdp({}, async (handle) => {
      const response = await httpCall(handle.url, "/json/version", {
        headers: { host: "evil.example" },
      });
      assert.equal(response.status, 403);
      assert.equal(response.body, "non-loopback Host header rejected");

      const upgrade = await WsClient.connect(handle.wsEndpoint, {
        headers: { host: "evil.example" },
      });
      assert.equal(upgrade.status, 403);
      assert.equal(upgrade.body, "non-loopback Host header rejected");
    });
  });

  test("rejects Origin and browser Fetch Metadata on HTTP and WebSocket upgrades", async () => {
    await withCdp({}, async (handle) => {
      const origin = await httpCall(handle.url, "/json/version", {
        headers: { origin: "http://evil.example" },
      });
      assert.equal(origin.status, 403);
      assert.equal(origin.body, "Origin header rejected");

      const fetchSite = await httpCall(handle.url, "/json/version", {
        headers: { "sec-fetch-site": "cross-site" },
      });
      assert.equal(fetchSite.status, 403);
      assert.equal(fetchSite.body, "Sec-Fetch-* header rejected");

      const fetchMode = await httpCall(handle.url, "/json/version", {
        headers: { "sec-fetch-mode": "navigate" },
      });
      assert.equal(fetchMode.status, 403);

      const fetchUser = await httpCall(handle.url, "/json/version", {
        headers: { "sec-fetch-user": "?1" },
      });
      assert.equal(fetchUser.status, 403);

      const none = await httpCall(handle.url, "/json/version", {
        headers: {
          "sec-fetch-site": "none",
          "sec-fetch-mode": "cors",
          "sec-fetch-dest": "empty",
        },
      });
      assert.equal(none.status, 200);

      const originUpgrade = await WsClient.connect(handle.wsEndpoint, {
        headers: { origin: "http://evil.example" },
      });
      assert.equal(originUpgrade.status, 403);
      assert.equal(originUpgrade.body, "Origin header rejected");

      const siteUpgrade = await WsClient.connect(handle.wsEndpoint, {
        headers: { "sec-fetch-site": "cross-site" },
      });
      assert.equal(siteUpgrade.status, 403);
      assert.equal(siteUpgrade.body, "Sec-Fetch-* header rejected");
    });
  });

  test("validates page targets over HTTP", async () => {
    await withCdp({}, async (handle) => {
      const invalid = await httpCall(handle.url, "/devtools/page/abc");
      assert.equal(invalid.status, 400);
      assert.equal(invalid.body, "invalid page target");

      const unknown = await httpCall(handle.url, "/devtools/page/404");
      assert.equal(unknown.status, 404);
      assert.equal(unknown.body, "unknown page target");

      const plain = await httpCall(handle.url, "/devtools/browser");
      assert.equal(plain.status, 400);
      assert.equal(plain.body, "not a websocket request");
    });
  });

  test("rejects unknown page target upgrades", async () => {
    await withCdp({}, async (handle) => {
      const unknownUpgrade = await WsClient.connect(
        handle.wsEndpoint.replace("/devtools/browser", "/devtools/page/404"),
      );
      assert.equal(unknownUpgrade.status, 404);
      assert.equal(unknownUpgrade.body, "unknown page target");
    });
  });

  test("computes the handshake accept key on a page upgrade", async () => {
    await withCdp({}, async (handle) => {
      const pageUpgrade = await WsClient.connect(
        handle.wsEndpoint.replace("/devtools/browser", "/devtools/page/7"),
      );
      assert.equal(pageUpgrade.status, 101);
      assert.equal(
        pageUpgrade.headers["sec-websocket-accept"],
        webSocketAccept(pageUpgrade.key),
      );
      pageUpgrade.client.destroy();
    });
  });

  test("rejects unsupported websocket versions", async () => {
    await withCdp({}, async (handle) => {
      const badVersion = await WsClient.connect(handle.wsEndpoint, {
        headers: { "sec-websocket-version": "12" },
      });
      assert.equal(badVersion.status, 426);
      assert.equal(badVersion.body, "unsupported websocket version");
      assert.equal(badVersion.headers["sec-websocket-version"], "13");
    });
  });

  test("runs a masked, fragmented, pinged, timed, and cleanly closed CDP session", async () => {
    await withCdp({}, async (handle) => {
      const upgrade = await WsClient.connect(handle.wsEndpoint);
      assert.equal(upgrade.status, 101);
      const client = upgrade.client;

      client.sendText(
        JSON.stringify({ id: 1, method: "Runtime.evaluate" }),
      );
      const reply = JSON.parse(await client.nextText());
      assert.deepEqual(reply, {
        id: 1,
        result: { method: "Runtime.evaluate" },
      });

      const fragmented = Buffer.from(
        JSON.stringify({ id: 2, method: "Page.navigate" }),
      );
      client.sendFrame(0x1, fragmented.subarray(0, 7), { fin: false });
      client.sendFrame(0x0, fragmented.subarray(7), { fin: true });
      const fragmentedReply = JSON.parse(await client.nextText());
      assert.deepEqual(fragmentedReply, {
        id: 2,
        result: { method: "Page.navigate" },
      });

      client.sendFrame(0x9, Buffer.from("ping-payload"));
      const pong = await client.nextFrame();
      assert.equal(pong.opcode, 0xa);
      assert.equal(pong.payload.toString("utf8"), "ping-payload");

      client.sendText(JSON.stringify({ id: 3, method: "Test.arm" }));
      let fired = false;
      for (let index = 0; index < 3 && !fired; index += 1) {
        const message = JSON.parse(await client.nextText());
        if (message.method === "Test.fired") fired = true;
      }
      assert.equal(fired, true);

      client.sendClose(1000);
      const close = await client.nextFrame();
      assert.equal(close.opcode, 0x8);
      assert.equal(close.payload.readUInt16BE(0), 1000);
      client.destroy();
    });
  });

  test("closes oversized frames and messages with 1009", async () => {
    await withCdp(
      { maxFrameBytes: 64, maxMessageBytes: 32 },
      async (handle) => {
        const frameUpgrade = await WsClient.connect(handle.wsEndpoint);
        frameUpgrade.client.sendDeclaredFrame(0x1, 200);
        const frameClose = await frameUpgrade.client.nextFrame();
        assert.equal(frameClose.opcode, 0x8);
        assert.equal(frameClose.payload.readUInt16BE(0), 1009);
        frameUpgrade.client.destroy();

        const messageUpgrade = await WsClient.connect(handle.wsEndpoint);
        messageUpgrade.client.sendFrame(
          0x1,
          Buffer.from("12345678901234567890"),
          { fin: false },
        );
        messageUpgrade.client.sendFrame(
          0x0,
          Buffer.from("12345678901234567890"),
          { fin: true },
        );
        const messageClose = await messageUpgrade.client.nextFrame();
        assert.equal(messageClose.opcode, 0x8);
        assert.equal(messageClose.payload.readUInt16BE(0), 1009);
        messageUpgrade.client.destroy();
      },
    );
  });
});

describe("serveWebDriver", () => {
  test("answers Classic commands, including a pending reply settled by step", async () => {
    await withWebDriver({}, async (handle) => {
      const created = await httpCall(handle.url, "/session", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: "{}",
      });
      assert.equal(created.status, 200);
      assert.equal(created.headers["cache-control"], "no-cache");
      assert.equal(JSON.parse(created.body).value.sessionId, "s1");

      const immediate = await httpCall(handle.url, "/session/s1/url", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ url: "about:blank" }),
      });
      assert.equal(immediate.status, 200);
      assert.equal(JSON.parse(immediate.body).value, null);

      const pending = await httpCall(handle.url, "/session/s1/url", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ url: "pending" }),
      });
      assert.equal(pending.status, 200);
      assert.equal(JSON.parse(pending.body).value, null);

      const unknown = await httpCall(handle.url, "/session/s1/title");
      assert.equal(unknown.status, 404);
      assert.equal(JSON.parse(unknown.body).value.error, "unknown command");
    });
  });

  test("rejects non-JSON bodies and oversized bodies", async () => {
    await withWebDriver({ maxBodyBytes: 64 }, async (handle) => {
      const media = await httpCall(handle.url, "/session", {
        method: "POST",
        headers: { "content-type": "text/plain" },
        body: "{}",
      });
      assert.equal(media.status, 415);
      assert.equal(
        media.body,
        "Content-Type must be application/json",
      );

      const oversized = await httpCall(handle.url, "/session", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: "x".repeat(4096),
      });
      assert.equal(oversized.status, 413);
      assert.equal(oversized.body, "request body too large");
    });
  });

  test("enforces guards on Classic HTTP and BiDi upgrades", async () => {
    await withWebDriver({}, async (handle) => {
      const host = await httpCall(handle.url, "/status", {
        headers: { host: "evil.example" },
      });
      assert.equal(host.status, 403);
      assert.equal(host.body, "non-loopback Host header rejected");
      assert.equal(host.headers["cache-control"], "no-cache");

      const origin = await httpCall(handle.url, "/status", {
        headers: { origin: "http://evil.example" },
      });
      assert.equal(origin.status, 403);
      assert.equal(origin.body, "Origin header rejected");

      const site = await httpCall(handle.url, "/status", {
        headers: { "sec-fetch-site": "cross-site" },
      });
      assert.equal(site.status, 403);
      assert.equal(site.body, "Sec-Fetch-* header rejected");

      const upgrade = await WsClient.connect(
        `${handle.url.replace("http://", "ws://")}/session`,
        { headers: { host: "evil.example" } },
      );
      assert.equal(upgrade.status, 403);
      assert.equal(upgrade.body, "non-loopback Host header rejected");

      const originUpgrade = await WsClient.connect(
        `${handle.url.replace("http://", "ws://")}/session`,
        { headers: { origin: "http://evil.example" } },
      );
      assert.equal(originUpgrade.status, 403);
      assert.equal(originUpgrade.body, "Origin header rejected");

      const siteUpgrade = await WsClient.connect(
        `${handle.url.replace("http://", "ws://")}/session`,
        { headers: { "sec-fetch-site": "cross-site" } },
      );
      assert.equal(siteUpgrade.status, 403);
      assert.equal(siteUpgrade.body, "Sec-Fetch-* header rejected");
    });
  });

  test("rejects unknown BiDi paths", async () => {
    await withWebDriver({}, async (handle) => {
      const base = handle.url.replace("http://", "ws://");
      const unknownPath = await WsClient.connect(`${base}/nope`);
      assert.equal(unknownPath.status, 404);
      assert.equal(unknownPath.body, "unknown WebDriver BiDi endpoint");
    });
  });

  test("rejects unknown BiDi sessions", async () => {
    await withWebDriver({}, async (handle) => {
      const base = handle.url.replace("http://", "ws://");
      const unknownSession = await WsClient.connect(`${base}/session/nope`);
      assert.equal(unknownSession.status, 404);
      assert.deepEqual(JSON.parse(unknownSession.body), {
        value: {
          error: "invalid session id",
          message: "nope",
          stacktrace: "",
        },
      });
      assert.equal(unknownSession.headers["cache-control"], "no-cache");
    });
  });

  test("upgrades standalone and attached BiDi sessions", async () => {
    await withWebDriver({}, async (handle) => {
      const base = handle.url.replace("http://", "ws://");
      const standalone = await WsClient.connect(`${base}/session`);
      assert.equal(standalone.status, 101);
      standalone.client.destroy();

      const attached = await WsClient.connect(`${base}/session/s1`);
      assert.equal(attached.status, 101);
      attached.client.destroy();
    });
  });

  test("round-trips BiDi text frames and step-driven events", async () => {
    await withWebDriver({}, async (handle) => {
      const base = handle.url.replace("http://", "ws://");
      const upgrade = await WsClient.connect(`${base}/session`);
      assert.equal(upgrade.status, 101);
      const client = upgrade.client;

      client.sendText(
        JSON.stringify({ id: 1, method: "session.status" }),
      );
      assert.deepEqual(JSON.parse(await client.nextText()), {
        id: 1,
        result: { ready: true },
      });

      client.sendText(
        JSON.stringify({ id: 2, method: "session.publish" }),
      );
      assert.deepEqual(JSON.parse(await client.nextText()), {
        id: 2,
        result: {},
      });
      const event = JSON.parse(await client.nextText());
      assert.equal(event.method, "session.subscribed");

      client.sendClose(1000);
      const close = await client.nextFrame();
      assert.equal(close.opcode, 0x8);
      assert.equal(close.payload.readUInt16BE(0), 1000);
      client.destroy();
    });
  });
});
