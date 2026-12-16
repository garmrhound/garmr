// Worked example `garmr-callout/v1` policy service in Hono (Node.js).
//
// Implements:
// - Constant-time HMAC-SHA256 verification of `garmr-signature` over exact raw
//   request bytes with a 300-second replay window (`CALLOUT_SIGNING_SECRET` or
//   `CALLOUT_SIGNING_SECRET_FILE`, >= 32 bytes).
// - Hard 1 MiB request body cap (413 Payload Too Large).
// - Typed `garmr-callout/v1` contract (see `types.d.ts`) ignoring unknown fields.
// - Office-hours policy (weekdays 09:00-17:00 UTC by default, configurable via
//   `OFFICE_HOURS_START` and `OFFICE_HOURS_END`).

import { createHmac, timingSafeEqual } from "node:crypto";
import { readFileSync } from "node:fs";
import { serve } from "@hono/node-server";
import { Hono } from "hono";

const MAX_BODY_BYTES = 1_048_576; // 1 MiB
const MAX_SIGNATURE_AGE_SECONDS = 300;
const MIN_SECRET_BYTES = 32;

function loadSigningSecret() {
  const envVal = process.env.CALLOUT_SIGNING_SECRET;
  const filePath = process.env.CALLOUT_SIGNING_SECRET_FILE;
  if (envVal && filePath) {
    throw new Error(
      "set only one of CALLOUT_SIGNING_SECRET or CALLOUT_SIGNING_SECRET_FILE"
    );
  }
  let raw;
  if (filePath) {
    raw = readFileSync(filePath, "utf8").trim();
  } else if (envVal) {
    raw = envVal;
  } else {
    throw new Error(
      "CALLOUT_SIGNING_SECRET (or CALLOUT_SIGNING_SECRET_FILE) is required"
    );
  }
  const secret = Buffer.from(raw, "utf8");
  if (secret.length < MIN_SECRET_BYTES) {
    throw new Error(
      `CALLOUT_SIGNING_SECRET must be at least ${MIN_SECRET_BYTES} bytes`
    );
  }
  return secret;
}

function verifySignature(header, body, secret) {
  if (!header) return false;
  let tsStr = null;
  let sigHex = null;
  for (const part of header.split(",")) {
    const eq = part.indexOf("=");
    if (eq === -1) continue;
    const key = part.slice(0, eq).trim();
    const value = part.slice(eq + 1).trim();
    if (key === "t" && tsStr === null) tsStr = value;
    else if (key === "v1" && sigHex === null) sigHex = value;
  }
  if (!tsStr || !sigHex || !/^[0-9]+$/.test(tsStr) || !/^[0-9a-f]{64}$/.test(sigHex)) {
    return false;
  }
  const ts = Number(tsStr);
  const now = Math.floor(Date.now() / 1000);
  if (Math.abs(now - ts) > MAX_SIGNATURE_AGE_SECONDS) {
    return false;
  }
  const expected = createHmac("sha256", secret)
    .update(`${ts}.`)
    .update(body)
    .digest();
  const provided = Buffer.from(sigHex, "hex");
  return provided.length === expected.length && timingSafeEqual(provided, expected);
}

async function readBoundedBody(request) {
  const lenHeader = request.headers.get("content-length");
  if (lenHeader !== null) {
    const declared = Number(lenHeader);
    if (!Number.isInteger(declared) || declared < 0) {
      return { error: 400 };
    }
    if (declared > MAX_BODY_BYTES) {
      return { error: 413 };
    }
  }
  if (!request.body) {
    return { body: Buffer.alloc(0) };
  }
  const chunks = [];
  let total = 0;
  for await (const chunk of request.body) {
    const buf = Buffer.from(chunk);
    total += buf.length;
    if (total > MAX_BODY_BYTES) {
      return { error: 413 };
    }
    chunks.push(buf);
  }
  return { body: Buffer.concat(chunks, total) };
}

function inOfficeHours(nowUtc) {
  const startHour = Number(process.env.OFFICE_HOURS_START ?? "9");
  const endHour = Number(process.env.OFFICE_HOURS_END ?? "17");
  const day = nowUtc.getUTCDay(); // Sunday=0, Monday=1..Friday=5, Saturday=6
  const hour = nowUtc.getUTCHours();
  return day >= 1 && day <= 5 && hour >= startHour && hour < endHour;
}

const SIGNING_SECRET = loadSigningSecret();
const app = new Hono();

app.post("/v1/check", async (c) => {
  const read = await readBoundedBody(c.req.raw);
  if (read.error === 413) {
    return c.json({ error: "request body too large" }, 413);
  }
  if (read.error === 400) {
    return c.json({ error: "invalid content-length" }, 400);
  }
  const body = read.body;

  if (!verifySignature(c.req.header("garmr-signature"), body, SIGNING_SECRET)) {
    return c.json({ error: "invalid signature" }, 401);
  }

  /** @type {import("./types.d.ts").CalloutRequest} */
  let payload;
  try {
    payload = JSON.parse(body.toString("utf8"));
  } catch {
    return c.json({ error: "invalid json" }, 400);
  }
  if (
    !payload ||
    typeof payload !== "object" ||
    payload.version !== "garmr-callout/v1" ||
    payload.slot !== "policy" ||
    typeof payload.request_id !== "string" ||
    typeof payload.estimate !== "boolean"
  ) {
    return c.json({ error: "invalid request" }, 400);
  }

  // Note: payload.estimate is true on /garmr/v1/estimate/*; do not mutate
  // external counters or quotas when estimate is true.
  if (inOfficeHours(new Date())) {
    return c.json({ decision: "allow" }, 200);
  }
  return c.json({ decision: "deny", reason: "outside_office_hours" }, 200);
});

const host = process.env.HOST ?? "127.0.0.1";
const port = Number(process.env.PORT ?? "8082");

serve({ fetch: app.fetch, hostname: host, port }, (info) => {
  console.log(`garmr-callout-hono listening on http://${info.address}:${info.port}`);
});
