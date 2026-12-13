#!/usr/bin/env node
import crypto from "node:crypto";
import fs from "node:fs/promises";
import http from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  McpServer,
  ResourceTemplate,
  acceptedContent,
  createMcpHandler,
  createRequestStateCodec,
  fromJsonSchema,
  inputRequired,
} from "@modelcontextprotocol/server";
import { z } from "zod";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../..");
const FIXTURES_DIR = path.join(REPO_ROOT, "tests", "it", "mcp", "fixtures");

const SDK_NAME = "@modelcontextprotocol/server";
const SDK_VERSION = "2.5.0";
const REVISION = "2026-07-28";
const RECORDER_PATH = "scripts/mcp/record-fixtures.sh";

const CACHE_PUBLIC_60S = { ttlMs: 60000, cacheScope: "public" };

// Ephemeral per-run HMAC key for requestState integrity (never a secret; only
// used for this local loopback recording run).
const requestStateCodec = createRequestStateCodec({
  key: crypto.randomBytes(32),
  ttlSeconds: 300,
});

function freshTraceparent() {
  const traceId = crypto.randomBytes(16).toString("hex");
  const spanId = crypto.randomBytes(8).toString("hex");
  return `00-${traceId}-${spanId}-01`;
}

function modernMeta() {
  return {
    "io.modelcontextprotocol/protocolVersion": REVISION,
    "io.modelcontextprotocol/clientCapabilities": {
      elicitation: { form: {} },
    },
    "io.modelcontextprotocol/clientInfo": {
      name: "garmr-fixture-recorder",
      version: "0.1.0",
    },
    traceparent: freshTraceparent(),
  };
}

function buildSearchServer() {
  const server = new McpServer(
    { name: "local-mcp-search", version: "0.1.0" },
    {
      capabilities: { tools: {}, resources: {}, prompts: {} },
      cacheHints: {
        "server/discover": CACHE_PUBLIC_60S,
        "tools/list": CACHE_PUBLIC_60S,
      },
      requestState: {
        verify: (state) => requestStateCodec.verify(state),
      },
    },
  );

  const confirmSchema = z.object({ approved: z.boolean() });

  server.registerTool(
    "web",
    {
      description: "Search the public web",
      inputSchema: z.object({
        query: z.string(),
        mode: z.string().optional(),
      }),
    },
    async ({ query, mode }, ctx) => {
      if (mode === "tool_error") {
        return {
          isError: true,
          content: [{ type: "text", text: "Upstream search index returned 503" }],
        };
      }
      if (mode === "needs_confirmation") {
        const confirmed = acceptedContent(ctx.mcpReq.inputResponses, "confirm", confirmSchema);
        const priorState = ctx.mcpReq.requestState();
        if (confirmed?.approved !== true || priorState === undefined) {
          const minted = await requestStateCodec.mint({ step: 1, query });
          return inputRequired({
            requestState: minted,
            inputRequests: {
              confirm: inputRequired.elicit({
                message: "Confirm paid deep search?",
                requestedSchema: confirmSchema,
              }),
            },
          });
        }
        return {
          isError: false,
          content: [{ type: "text", text: `Search result for: ${query}` }],
        };
      }
      return {
        isError: false,
        content: [{ type: "text", text: `Search result for: ${query}` }],
      };
    },
  );

  server.registerTool(
    "news",
    {
      description: "Search recent news",
      inputSchema: z.object({ query: z.string() }),
    },
    async ({ query }) => ({
      isError: false,
      content: [{ type: "text", text: `News result for: ${query}` }],
    }),
  );

  server.registerTool(
    "internal_index",
    {
      description: "Search private internal index",
      inputSchema: z.object({ query: z.string() }),
    },
    async ({ query }) => ({
      isError: false,
      content: [{ type: "text", text: `Internal index result for: ${query}` }],
    }),
  );

  return server;
}

function buildFilesServer() {
  const server = new McpServer(
    { name: "local-mcp-files", version: "0.1.0" },
    {
      capabilities: { tools: {} },
      cacheHints: {
        "server/discover": CACHE_PUBLIC_60S,
        "tools/list": CACHE_PUBLIC_60S,
      },
    },
  );

  server.registerTool(
    "read",
    {
      description: "Read a file",
      inputSchema: z.object({ path: z.string() }),
    },
    async ({ path: filePath }) => ({
      isError: false,
      content: [{ type: "text", text: `Contents of ${filePath}` }],
    }),
  );

  server.registerTool(
    "write",
    {
      description: "Write a file",
      inputSchema: z.object({ path: z.string(), content: z.string() }),
    },
    async ({ path: filePath }) => ({
      isError: false,
      content: [{ type: "text", text: `Wrote ${filePath}` }],
    }),
  );

  server.registerTool(
    "delete",
    {
      description: "Delete a file",
      inputSchema: z.object({ path: z.string() }),
    },
    async ({ path: filePath }) => ({
      isError: false,
      content: [{ type: "text", text: `Deleted ${filePath}` }],
    }),
  );

  server.registerTool(
    "list",
    {
      description: "List directory entries",
      inputSchema: z.object({ path: z.string().optional() }),
    },
    async ({ path: dirPath }) => ({
      isError: false,
      content: [{ type: "text", text: `Entries in ${dirPath ?? "/"}` }],
    }),
  );

  server.registerTool(
    "read_with_header",
    {
      description: "Read a file with path mirrored into Mcp-Param-path",
      inputSchema: fromJsonSchema({
        type: "object",
        properties: {
          path: {
            type: "string",
            "x-mcp-header": "path",
          },
        },
        required: ["path"],
      }),
    },
    async ({ path: filePath }) => ({
      isError: false,
      content: [{ type: "text", text: `Contents of ${filePath}` }],
    }),
  );

  return server;
}

function buildDocsServer() {
  const server = new McpServer(
    { name: "local-mcp-docs", version: "0.1.0" },
    {
      capabilities: { resources: {}, prompts: {} },
      cacheHints: {
        "server/discover": CACHE_PUBLIC_60S,
        "resources/list": CACHE_PUBLIC_60S,
        "resources/templates/list": CACHE_PUBLIC_60S,
        "prompts/list": CACHE_PUBLIC_60S,
      },
    },
  );

  server.registerResource(
    "a.md",
    "file:///docs/a.md",
    { mimeType: "text/markdown" },
    async (uri) => ({
      contents: [
        {
          uri: uri.href,
          mimeType: "text/markdown",
          text: "# Document A\nPublic documentation.",
        },
      ],
    }),
  );

  server.registerResource(
    "keys.txt",
    "file:///secrets/keys.txt",
    { mimeType: "text/plain" },
    async (uri) => ({
      contents: [
        {
          uri: uri.href,
          mimeType: "text/plain",
          text: "placeholder-non-secret-fixture",
        },
      ],
    }),
  );

  server.registerResource(
    "Public docs",
    new ResourceTemplate("file:///docs/{name}", { list: undefined }),
    { mimeType: "text/markdown" },
    async (uri, { name }) => ({
      contents: [
        {
          uri: uri.href,
          mimeType: "text/markdown",
          text: `# ${name}\nPublic documentation.`,
        },
      ],
    }),
  );

  server.registerResource(
    "Private secrets",
    new ResourceTemplate("file:///secrets/{name}", { list: undefined }),
    { mimeType: "text/plain" },
    async (uri, { name }) => ({
      contents: [
        {
          uri: uri.href,
          mimeType: "text/plain",
          text: `Restricted: ${name}`,
        },
      ],
    }),
  );

  server.registerPrompt(
    "summarise",
    {
      description: "Summarise a document",
      argsSchema: z.object({ topic: z.string() }),
    },
    async ({ topic }) => ({
      description: "Summarise a document",
      messages: [
        {
          role: "user",
          content: { type: "text", text: `Summarise ${topic}.` },
        },
      ],
    }),
  );

  server.registerPrompt(
    "admin_audit",
    {
      description: "Internal audit prompt",
    },
    async () => ({
      description: "Internal audit prompt",
      messages: [
        {
          role: "user",
          content: { type: "text", text: "Run internal audit." },
        },
      ],
    }),
  );

  return server;
}

function buildSpellingServer() {
  const server = new McpServer(
    { name: "local-mcp-spelling", version: "0.1.0" },
    {
      capabilities: { resources: {} },
      cacheHints: {
        "server/discover": CACHE_PUBLIC_60S,
        "resources/list": CACHE_PUBLIC_60S,
      },
    },
  );

  const echoExactUri = async (_uri, ctx) => {
    const exactUri = ctx?.http?.req?.headers?.get("mcp-name") ?? _uri.href;
    return {
      contents: [
        {
          uri: exactUri,
          mimeType: "text/plain",
          text: `Exact URI received: ${exactUri}`,
        },
      ],
    };
  };

  server.registerResource(
    "exact-spelling-resource",
    "x://Host/a%7Eb",
    { mimeType: "text/plain" },
    echoExactUri,
  );

  server.registerResource(
    "exact-spelling-upper",
    new ResourceTemplate("x://{host}/{segment}", { list: undefined }),
    { mimeType: "text/plain" },
    async (_uri, _vars, ctx) => echoExactUri(_uri, ctx),
  );

  return server;
}

async function startLoopbackMcpServer(factory) {
  const autoHandler = createMcpHandler(factory, {
    legacy: "reject",
    responseMode: "auto",
  });
  const sseHandler = createMcpHandler(factory, {
    legacy: "reject",
    responseMode: "sse",
    keepAliveMs: 0,
  });

  const httpServer = http.createServer(async (req, res) => {
    try {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const rawBody = Buffer.concat(chunks);

      const url = `http://${req.headers.host ?? "127.0.0.1"}${req.url ?? "/mcp"}`;
      const headers = new Headers();
      for (const [k, v] of Object.entries(req.headers)) {
        if (Array.isArray(v)) {
          for (const item of v) headers.append(k, item);
        } else if (v !== undefined) {
          headers.set(k, v);
        }
      }

      const webReq = new Request(url, {
        method: req.method ?? "POST",
        headers,
        body: req.method === "GET" || req.method === "HEAD" ? undefined : rawBody,
      });

      const accept = (req.headers["accept"] ?? "").toString();
      const wantsSseOnly =
        accept.includes("text/event-stream") && !accept.includes("application/json");
      const activeHandler = wantsSseOnly ? sseHandler : autoHandler;

      const webRes = await activeHandler.fetch(webReq);
      res.statusCode = webRes.status;
      webRes.headers.forEach((value, key) => {
        res.setHeader(key, value);
      });

      if (webRes.body) {
        if (wantsSseOnly) {
          // Stream chunks without buffering so transfer-encoding: chunked is preserved
          for await (const chunk of webRes.body) {
            res.write(chunk);
          }
          res.end();
        } else {
          const buf = Buffer.from(await webRes.arrayBuffer());
          if (!res.hasHeader("content-length")) {
            res.setHeader("content-length", String(buf.byteLength));
          }
          res.end(buf);
        }
      } else {
        res.end();
      }
    } catch (err) {
      res.statusCode = 500;
      res.setHeader("content-type", "text/plain");
      res.end(String(err));
    }
  });

  await new Promise((resolve) => httpServer.listen(0, "127.0.0.1", resolve));
  const { port } = httpServer.address();

  return {
    port,
    close: async () => {
      await autoHandler.close();
      await sseHandler.close();
      await new Promise((resolve) => httpServer.close(resolve));
    },
  };
}

function sendLoopbackPost(port, pathName, headers, bodyObj) {
  return new Promise((resolve, reject) => {
    const payload = Buffer.from(JSON.stringify(bodyObj), "utf8");
    const req = http.request(
      {
        host: "127.0.0.1",
        port,
        path: pathName,
        method: "POST",
        headers: {
          ...headers,
          "content-length": String(payload.byteLength),
        },
      },
      (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => {
          const raw = Buffer.concat(chunks).toString("utf8");
          const respHeaders = {};
          for (const key of Object.keys(res.headers).sort()) {
            const val = res.headers[key];
            respHeaders[key] = Array.isArray(val) ? val.join(", ") : String(val);
          }
          const contentType = respHeaders["content-type"] ?? "";
          let parsedBody;
          if (contentType.startsWith("text/event-stream")) {
            parsedBody = raw;
          } else {
            parsedBody = JSON.parse(raw);
          }
          resolve({
            status: res.statusCode,
            headers: respHeaders,
            body: parsedBody,
          });
        });
      },
    );
    req.on("error", reject);
    req.write(payload);
    req.end();
  });
}

function sortedObject(obj) {
  const out = {};
  for (const k of Object.keys(obj).sort()) {
    out[k] = obj[k];
  }
  return out;
}

async function recordExchange({
  filename,
  port,
  serverSlug,
  description,
  headers,
  body,
}) {
  const response = await sendLoopbackPost(port, "/mcp", headers, body);
  const fixture = {
    sdk: SDK_NAME,
    sdk_version: SDK_VERSION,
    revision: REVISION,
    recorded_at: new Date().toISOString(),
    recorder: RECORDER_PATH,
    server: serverSlug,
    description,
    scrubbed: [],
    request: {
      method: "POST",
      path: "/mcp",
      headers: sortedObject(headers),
      body,
    },
    response,
  };

  await fs.writeFile(
    path.join(FIXTURES_DIR, filename),
    JSON.stringify(fixture, null, 2) + "\n",
    "utf8",
  );
  return fixture;
}

async function main() {
  await fs.mkdir(FIXTURES_DIR, { recursive: true });

  const search = await startLoopbackMcpServer(buildSearchServer);
  const files = await startLoopbackMcpServer(buildFilesServer);
  const docs = await startLoopbackMcpServer(buildDocsServer);
  const spelling = await startLoopbackMcpServer(buildSpellingServer);

  let nextId = 100;
  const id = () => ++nextId;

  const baseHeaders = (method, name) => {
    const h = {
      accept: "application/json, text/event-stream",
      "content-type": "application/json",
      "mcp-protocol-version": REVISION,
      "mcp-method": method,
    };
    if (name !== undefined) {
      h["mcp-name"] = name;
    }
    return h;
  };

  try {
    // 1. server_discover.json
    await recordExchange({
      filename: "server_discover.json",
      port: search.port,
      serverSlug: "search",
      description:
        "server/discover returning supported versions, capabilities, and caching metadata",
      headers: baseHeaders("server/discover"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "server/discover",
        params: { _meta: modernMeta() },
      },
    });

    // 2. tools_list_search.json
    await recordExchange({
      filename: "tools_list_search.json",
      port: search.port,
      serverSlug: "search",
      description:
        "tools/list on search server with public cacheScope before gateway filtering",
      headers: baseHeaders("tools/list"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/list",
        params: { _meta: modernMeta() },
      },
    });

    // 3. tools_list_files.json
    await recordExchange({
      filename: "tools_list_files.json",
      port: files.port,
      serverSlug: "files",
      description:
        "tools/list on files server including a tool with x-mcp-header parameter mirroring",
      headers: baseHeaders("tools/list"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/list",
        params: { _meta: modernMeta() },
      },
    });

    // 4. tools_call_complete.json
    await recordExchange({
      filename: "tools_call_complete.json",
      port: search.port,
      serverSlug: "search",
      description:
        "tools/call for search:web returning resultType complete with isError false",
      headers: baseHeaders("tools/call", "web"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "web",
          arguments: { query: "sensitive-query-do-not-log" },
          _meta: modernMeta(),
        },
      },
    });

    // 5. tools_call_is_error.json
    await recordExchange({
      filename: "tools_call_is_error.json",
      port: search.port,
      serverSlug: "search",
      description:
        "tools/call returning resultType complete with isError true (tool ran and failed)",
      headers: baseHeaders("tools/call", "web"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "web",
          arguments: { query: "outage", mode: "tool_error" },
          _meta: modernMeta(),
        },
      },
    });

    // 6. tools_call_protocol_error.json
    await recordExchange({
      filename: "tools_call_protocol_error.json",
      port: search.port,
      serverSlug: "search",
      description:
        "tools/call for an unknown tool returning a JSON-RPC protocol error",
      headers: baseHeaders("tools/call", "does_not_exist"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "does_not_exist",
          arguments: {},
          _meta: modernMeta(),
        },
      },
    });

    // 7. tools_call_input_required.json
    const inputReqFixture = await recordExchange({
      filename: "tools_call_input_required.json",
      port: search.port,
      serverSlug: "search",
      description:
        "tools/call returning resultType input_required with requestState and inputRequests",
      headers: baseHeaders("tools/call", "web"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "web",
          arguments: { query: "garmr", mode: "needs_confirmation" },
          _meta: modernMeta(),
        },
      },
    });

    const mintedState = inputReqFixture.response.body?.result?.requestState;
    if (typeof mintedState !== "string" || mintedState.length === 0) {
      throw new Error(
        `Expected requestState string from tools_call_input_required, got: ${JSON.stringify(inputReqFixture.response.body)}`,
      );
    }

    // 8. tools_call_input_followup.json
    await recordExchange({
      filename: "tools_call_input_followup.json",
      port: search.port,
      serverSlug: "search",
      description:
        "Follow-up tools/call echoing requestState and inputResponses, returning complete",
      headers: baseHeaders("tools/call", "web"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "web",
          arguments: { query: "garmr", mode: "needs_confirmation" },
          requestState: mintedState,
          inputResponses: {
            confirm: {
              action: "accept",
              content: { approved: true },
            },
          },
          _meta: modernMeta(),
        },
      },
    });

    // 9. tools_call_header_param.json
    await recordExchange({
      filename: "tools_call_header_param.json",
      port: files.port,
      serverSlug: "files",
      description:
        "tools/call mirroring argument path into Mcp-Param-path header",
      headers: {
        ...baseHeaders("tools/call", "read_with_header"),
        "mcp-param-path": "/private/secret-arg-value.txt",
      },
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "read_with_header",
          arguments: { path: "/private/secret-arg-value.txt" },
          _meta: modernMeta(),
        },
      },
    });

    // 10. tools_call_header_mismatch.json
    await recordExchange({
      filename: "tools_call_header_mismatch.json",
      port: files.port,
      serverSlug: "files",
      description:
        "tools/call where Mcp-Name disagrees with params.name (400 HeaderMismatch -32020)",
      headers: baseHeaders("tools/call", "read"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "delete",
          arguments: { path: "/etc/hosts" },
          _meta: modernMeta(),
        },
      },
    });

    // 11. tools_call_missing_version.json
    await recordExchange({
      filename: "tools_call_missing_version.json",
      port: files.port,
      serverSlug: "files",
      description:
        "tools/call missing MCP-Protocol-Version header (400 HeaderMismatch -32020)",
      headers: {
        accept: "application/json, text/event-stream",
        "content-type": "application/json",
        "mcp-method": "tools/call",
        "mcp-name": "read",
      },
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "read",
          arguments: { path: "/docs/a.md" },
          _meta: modernMeta(),
        },
      },
    });

    // 12. tools_call_old_revision.json
    await recordExchange({
      filename: "tools_call_old_revision.json",
      port: files.port,
      serverSlug: "files",
      description:
        "2025-11-25 tools/call with Mcp-Session-Id refused naming 2026-07-28",
      headers: {
        accept: "application/json, text/event-stream",
        "content-type": "application/json",
        "mcp-protocol-version": "2025-11-25",
        "mcp-session-id": "session-legacy-001",
      },
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "read",
          arguments: { path: "/docs/a.md" },
        },
      },
    });

    // 13. removed_method_ping.json
    await recordExchange({
      filename: "removed_method_ping.json",
      port: files.port,
      serverSlug: "files",
      description: "Removed ping method refused on MCP revision 2026-07-28",
      headers: baseHeaders("ping"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "ping",
        params: { _meta: modernMeta() },
      },
    });

    // 14. resources_list_docs.json
    await recordExchange({
      filename: "resources_list_docs.json",
      port: docs.port,
      serverSlug: "docs",
      description: "resources/list on docs server with public cacheScope",
      headers: baseHeaders("resources/list"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "resources/list",
        params: { _meta: modernMeta() },
      },
    });

    // 15. resources_read_docs.json
    await recordExchange({
      filename: "resources_read_docs.json",
      port: docs.port,
      serverSlug: "docs",
      description: "resources/read for file:///docs/a.md",
      headers: baseHeaders("resources/read", "file:///docs/a.md"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "resources/read",
        params: {
          uri: "file:///docs/a.md",
          _meta: modernMeta(),
        },
      },
    });

    // 16. resources_templates_list_docs.json
    await recordExchange({
      filename: "resources_templates_list_docs.json",
      port: docs.port,
      serverSlug: "docs",
      description:
        "resources/templates/list returning allowed and disallowed URI templates",
      headers: baseHeaders("resources/templates/list"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "resources/templates/list",
        params: { _meta: modernMeta() },
      },
    });

    // 17. resources_list_spelling.json
    await recordExchange({
      filename: "resources_list_spelling.json",
      port: spelling.port,
      serverSlug: "spelling",
      description:
        "resources/list naming x://Host/a%7Eb for exact-spelling preservation",
      headers: baseHeaders("resources/list"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "resources/list",
        params: { _meta: modernMeta() },
      },
    });

    // 18. resources_read_spelling_mixed.json
    await recordExchange({
      filename: "resources_read_spelling_mixed.json",
      port: spelling.port,
      serverSlug: "spelling",
      description:
        "resources/read for x://Host/a%7Eb forwarded byte-for-byte as sent",
      headers: baseHeaders("resources/read", "x://Host/a%7Eb"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "resources/read",
        params: {
          uri: "x://Host/a%7Eb",
          _meta: modernMeta(),
        },
      },
    });

    // 19. resources_read_spelling_upper.json
    await recordExchange({
      filename: "resources_read_spelling_upper.json",
      port: spelling.port,
      serverSlug: "spelling",
      description:
        "resources/read for x://HOST/a%7eb forwarded byte-for-byte as sent",
      headers: baseHeaders("resources/read", "x://HOST/a%7eb"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "resources/read",
        params: {
          uri: "x://HOST/a%7eb",
          _meta: modernMeta(),
        },
      },
    });

    // 20. prompts_list.json
    await recordExchange({
      filename: "prompts_list.json",
      port: docs.port,
      serverSlug: "docs",
      description:
        "prompts/list returning summarise and admin_audit with public cacheScope",
      headers: baseHeaders("prompts/list"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "prompts/list",
        params: { _meta: modernMeta() },
      },
    });

    // 21. prompts_get_summarise.json
    await recordExchange({
      filename: "prompts_get_summarise.json",
      port: docs.port,
      serverSlug: "docs",
      description: "prompts/get for summarise returning PromptMessages",
      headers: baseHeaders("prompts/get", "summarise"),
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "prompts/get",
        params: {
          name: "summarise",
          arguments: { topic: "ADR 0009" },
          _meta: modernMeta(),
        },
      },
    });

    // 22. tools_call_sse_complete.json
    await recordExchange({
      filename: "tools_call_sse_complete.json",
      port: search.port,
      serverSlug: "search",
      description:
        "tools/call answered over Streamable HTTP text/event-stream",
      headers: {
        accept: "text/event-stream",
        "content-type": "application/json",
        "mcp-protocol-version": REVISION,
        "mcp-method": "tools/call",
        "mcp-name": "web",
      },
      body: {
        jsonrpc: "2.0",
        id: id(),
        method: "tools/call",
        params: {
          name: "web",
          arguments: { query: "sse-stream" },
          _meta: modernMeta(),
        },
      },
    });

    console.log(`Recorded 22 MCP ${REVISION} fixtures into ${FIXTURES_DIR}`);
  } finally {
    await Promise.all([
      search.close(),
      files.close(),
      docs.close(),
      spelling.close(),
    ]);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
