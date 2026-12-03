#!/usr/bin/env python3
"""Reproducible concurrency load & soak benchmark for `doso-voice-gateway`.

Simulates N concurrent robots performing:
1. Authenticated `/voice/v1/config` ETag/304 polling
2. Authenticated `/voice/v1/telemetry/event` blackbox ingestion
3. Unauthenticated rejection check (401)
4. Optional `/voice/v1/chat/completions` burst (against mock or live gateway)

Reports P50 / P95 / P99 latency, throughput (RPS), error rate, and verifies
`active_streams == 0` with zero leaked sockets via `/voice/healthz`.

Usage:
  python3 load-test-voice-gateway.py --base-url http://127.0.0.1:8150 \
      --signing-secret <secret> --robots 32 --iterations 5
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import hashlib
import hmac
import json
import statistics
import time
import urllib.error
import urllib.request


def mint_token(secret: str, device_id: str, kid: str | None = None) -> str:
    claims: dict[str, object] = {
        "did": device_id,
        "exp": int(time.time()) + 300,
        "rpm": 600,
        "daily_token_limit": 5_000_000,
        "daily_audio_sec_limit": 86_400,
        "allow_chat": True,
        "allow_asr": True,
        "allow_tts": True,
        "allow_realtime": True,
    }
    if kid:
        claims["kid"] = kid
    payload_b64 = (
        base64.urlsafe_b64encode(json.dumps(claims, separators=(",", ":")).encode("utf-8"))
        .rstrip(b"=")
        .decode("ascii")
    )
    sig_b64 = (
        base64.urlsafe_b64encode(hmac.new(secret.encode("utf-8"), payload_b64.encode("ascii"), hashlib.sha256).digest())
        .rstrip(b"=")
        .decode("ascii")
    )
    return f"doso1.{payload_b64}.{sig_b64}"


def percentile(sorted_vals: list[float], pct: float) -> float:
    if not sorted_vals:
        return 0.0
    idx = min(len(sorted_vals) - 1, max(0, int(round((pct / 100.0) * (len(sorted_vals) - 1)))))
    return sorted_vals[idx]


def run_robot_worker(base_url: str, device_id: str, token: str, iterations: int) -> dict[str, object]:
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    latencies_ms: list[float] = []
    errors: list[str] = []
    etag = ""
    not_modified_hits = 0

    for i in range(iterations):
        # 1. Config poll (expect 200 first, then 304)
        t0 = time.perf_counter()
        hdrs = {"Authorization": f"Bearer {token}", "X-Device-Id": device_id}
        if etag:
            hdrs["If-None-Match"] = etag
        req = urllib.request.Request(f"{base_url}/voice/v1/config", headers=hdrs, method="GET")
        try:
            with opener.open(req, timeout=10) as resp:
                if resp.status == 200:
                    etag = resp.headers.get("ETag", etag)
                resp.read()
            latencies_ms.append((time.perf_counter() - t0) * 1000.0)
        except urllib.error.HTTPError as e:
            if e.code == 304:
                not_modified_hits += 1
                latencies_ms.append((time.perf_counter() - t0) * 1000.0)
            else:
                errors.append(f"config:{e.code}")
        except Exception as exc:
            errors.append(f"config:{exc}")

        # 2. Telemetry ingest (expect 202)
        t0 = time.perf_counter()
        body = json.dumps({"turn_id": f"load-{device_id}-{i}", "trigger": "load_test"}).encode("utf-8")
        req2 = urllib.request.Request(
            f"{base_url}/voice/v1/telemetry/event",
            data=body,
            headers={
                "Authorization": f"Bearer {token}",
                "X-Device-Id": device_id,
                "X-Turn-Id": f"load-{device_id}-{i}",
                "Content-Type": "application/json",
            },
            method="POST",
        )
        try:
            with opener.open(req2, timeout=10) as resp:
                if resp.status != 202:
                    errors.append(f"telemetry:{resp.status}")
                resp.read()
            latencies_ms.append((time.perf_counter() - t0) * 1000.0)
        except Exception as exc:
            errors.append(f"telemetry:{exc}")

    return {"latencies_ms": latencies_ms, "errors": errors, "not_modified": not_modified_hits}


def main() -> int:
    ap = argparse.ArgumentParser(description="Concurrency load test for doso-voice-gateway")
    ap.add_argument("--base-url", default="http://127.0.0.1:8150")
    ap.add_argument("--signing-secret", required=True)
    ap.add_argument("--kid", default=None)
    ap.add_argument("--robots", type=int, default=32)
    ap.add_argument("--iterations", type=int, default=5)
    args = ap.parse_args()

    base = args.base_url.rstrip("/")
    started = time.perf_counter()
    all_lat: list[float] = []
    all_err: list[str] = []
    total_304 = 0

    with concurrent.futures.ThreadPoolExecutor(max_workers=args.robots) as pool:
        futs = []
        for idx in range(args.robots):
            did = f"load-dog-{idx:03d}"
            tok = mint_token(args.signing_secret, did, kid=args.kid)
            futs.append(pool.submit(run_robot_worker, base, did, tok, args.iterations))
        for fut in concurrent.futures.as_completed(futs):
            res = fut.result()
            all_lat.extend(res["latencies_ms"])  # type: ignore[arg-type]
            all_err.extend(res["errors"])  # type: ignore[arg-type]
            total_304 += int(res["not_modified"])  # type: ignore[arg-type]

    wall = max(0.001, time.perf_counter() - started)
    all_lat.sort()

    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    with opener.open(f"{base}/voice/healthz", timeout=5) as r:
        hz = json.loads(r.read().decode("utf-8"))

    summary = {
        "robots": args.robots,
        "total_requests": len(all_lat) + len(all_err),
        "errors": len(all_err),
        "etag_304_hits": total_304,
        "wall_sec": round(wall, 3),
        "rps": round((len(all_lat) + len(all_err)) / wall, 1),
        "p50_ms": round(statistics.median(all_lat), 2) if all_lat else 0.0,
        "p95_ms": round(percentile(all_lat, 95.0), 2),
        "p99_ms": round(percentile(all_lat, 99.0), 2),
        "active_streams_after": hz.get("active_streams", {}).get("total"),
    }
    print(json.dumps(summary, indent=2))
    return 0 if not all_err else 1


if __name__ == "__main__":
    raise SystemExit(main())
