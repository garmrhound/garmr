"""Worked example `garmr-callout/v1` policy service in FastAPI.

Implements:
- Constant-time HMAC-SHA256 verification of `garmr-signature` over raw request
  bytes with a 300-second replay window (`CALLOUT_SIGNING_SECRET` or
  `CALLOUT_SIGNING_SECRET_FILE`, >= 32 bytes).
- Hard 1 MiB request body cap (413 Payload Too Large).
- Typed `garmr-callout/v1` models that ignore unknown future fields.
- An office-hours policy (weekdays 09:00-17:00 UTC by default, configurable via
  `OFFICE_HOURS_START` and `OFFICE_HOURS_END`).
"""

from __future__ import annotations

from datetime import datetime, timezone
import hashlib
import hmac
import os
from pathlib import Path
import time
from typing import Literal

from fastapi import FastAPI, HTTPException, Request, Response
from fastapi.responses import JSONResponse
from pydantic import BaseModel, ConfigDict, ValidationError

MAX_BODY_BYTES = 1_048_576  # 1 MiB
MAX_SIGNATURE_AGE_SECONDS = 300
MIN_SECRET_BYTES = 32


class AliasTarget(BaseModel):
    model_config = ConfigDict(extra="ignore")

    provider: str
    model: str


class Identity(BaseModel):
    model_config = ConfigDict(extra="ignore")

    org: str
    team: str
    member: str
    key: str


class MessagePart(BaseModel):
    model_config = ConfigDict(extra="ignore")

    role: Literal["system", "developer", "user", "assistant"]
    text: str


class CalloutRequest(BaseModel):
    """`garmr-callout/v1` request projection. Unknown fields are ignored."""

    model_config = ConfigDict(extra="ignore")

    version: Literal["garmr-callout/v1"]
    slot: Literal["policy"]
    request_id: str
    estimate: bool
    kind: Literal["model_call"]
    endpoint: Literal["messages", "chat_completions"]
    provider: str
    model: str
    alias: str | None = None
    alias_targets: list[AliasTarget] | None = None
    cost_estimate_usd: str | None = None
    identity: Identity | None = None
    messages: list[MessagePart] | None = None
    messages_omitted: int | None = None


class AllowAnswer(BaseModel):
    decision: Literal["allow"] = "allow"


class DenyAnswer(BaseModel):
    decision: Literal["deny"] = "deny"
    reason: str


def _load_signing_secret() -> bytes:
    """Read CALLOUT_SIGNING_SECRET or CALLOUT_SIGNING_SECRET_FILE (>= 32 bytes)."""
    env_val = os.environ.get("CALLOUT_SIGNING_SECRET")
    file_path = os.environ.get("CALLOUT_SIGNING_SECRET_FILE")
    if env_val and file_path:
        raise RuntimeError(
            "set only one of CALLOUT_SIGNING_SECRET or CALLOUT_SIGNING_SECRET_FILE"
        )
    if file_path:
        raw = Path(file_path).read_text(encoding="utf-8").strip()
    elif env_val:
        raw = env_val
    else:
        raise RuntimeError(
            "CALLOUT_SIGNING_SECRET (or CALLOUT_SIGNING_SECRET_FILE) is required"
        )
    secret = raw.encode("utf-8")
    if len(secret) < MIN_SECRET_BYTES:
        raise RuntimeError(
            f"CALLOUT_SIGNING_SECRET must be at least {MIN_SECRET_BYTES} bytes"
        )
    return secret


def _verify_signature(header: str | None, body: bytes, secret: bytes) -> bool:
    if not header:
        return False
    timestamp_str: str | None = None
    sig_hex: str | None = None
    for part in header.split(","):
        key, sep, value = part.strip().partition("=")
        if not sep:
            continue
        if key == "t" and timestamp_str is None:
            timestamp_str = value
        elif key == "v1" and sig_hex is None:
            sig_hex = value
    if not timestamp_str or not sig_hex:
        return False
    if not (timestamp_str.isascii() and timestamp_str.isdigit()):
        return False
    if not (sig_hex.isascii() and len(sig_hex) == 64):
        return False
    try:
        ts = int(timestamp_str)
        provided = bytes.fromhex(sig_hex)
    except ValueError:
        return False
    if abs(int(time.time()) - ts) > MAX_SIGNATURE_AGE_SECONDS:
        return False
    expected = hmac.new(
        secret, f"{ts}.".encode("ascii") + body, hashlib.sha256
    ).digest()
    return len(provided) == len(expected) and hmac.compare_digest(provided, expected)


def _in_office_hours(now_utc: datetime) -> bool:
    start_hour = int(os.environ.get("OFFICE_HOURS_START", "9"))
    end_hour = int(os.environ.get("OFFICE_HOURS_END", "17"))
    # Monday=0 .. Friday=4
    return now_utc.weekday() < 5 and start_hour <= now_utc.hour < end_hour


SIGNING_SECRET = _load_signing_secret()
app = FastAPI(title="garmr-callout-fastapi", docs_url=None, redoc_url=None)


async def _read_bounded_body(request: Request) -> bytes:
    content_length = request.headers.get("content-length")
    if content_length is not None:
        try:
            declared = int(content_length)
        except ValueError as exc:
            raise HTTPException(status_code=400, detail="invalid content-length") from exc
        if declared < 0:
            raise HTTPException(status_code=400, detail="invalid content-length")
        if declared > MAX_BODY_BYTES:
            raise HTTPException(status_code=413, detail="request body too large")

    chunks = bytearray()
    async for chunk in request.stream():
        if len(chunks) + len(chunk) > MAX_BODY_BYTES:
            raise HTTPException(status_code=413, detail="request body too large")
        chunks.extend(chunk)
    return bytes(chunks)


@app.post("/v1/check")
async def check_policy(request: Request) -> Response:
    body = await _read_bounded_body(request)

    if not _verify_signature(
        request.headers.get("garmr-signature"), body, SIGNING_SECRET
    ):
        raise HTTPException(status_code=401, detail="invalid signature")

    try:
        payload = CalloutRequest.model_validate_json(body)
    except ValidationError as exc:
        raise HTTPException(status_code=400, detail="invalid request") from exc

    # Note: payload.estimate is True on /garmr/v1/estimate/*; do not mutate
    # external counters or quotas when estimate is True.
    if _in_office_hours(datetime.now(timezone.utc)):
        return JSONResponse(AllowAnswer().model_dump())

    return JSONResponse(DenyAnswer(reason="outside_office_hours").model_dump())
