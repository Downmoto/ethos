"""Compare consecutive turns in one isolated Ethos session. Only --live spends API credits."""

import argparse
import csv
import getpass
import json
import math
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener

ROOT = Path(__file__).resolve().parents[1]
BINARY = ROOT / "target/release/ethos"
MODEL = "openai/gpt-5.4-mini"
PROMPT = "Reply with only the word OK."
OUTPUT_CAP = 32
STOP_USD = 0.05


def install_key(home):
    # Write only in the private, stopped test home. Keep the key out of argv.
    key = getpass.getpass("OpenAI API key (hidden): ").strip()
    if not key or not key.isascii() or not key.isprintable() or " " in key:
        raise SystemExit("Invalid key. No turn sent.")
    directory = home / "secrets/providers"
    directory.mkdir(parents=True, exist_ok=True)
    with (directory / "openai").open("x") as secret:
        secret.write(key)


def start_session(api):
    workspace = api("/workspaces", {"name": "Usage scaling"})["id"]
    root = f"/workspaces/{workspace}"
    agent = api(root + "/agents", {
        "name": "Usage", "model": MODEL, "capabilities": [],
        "options": {"max_output_tokens": OUTPUT_CAP},
    })
    session = api(root + "/sessions", {"agent_id": agent["id"]})["id"]
    return f"{root}/sessions/{session}/turns", "?session_id=" + session


def run_turn(api, turns, query, number):
    turn = api(turns, {"content": PROMPT}, f"usage-{number}")["id"]
    deadline = time.monotonic() + 130
    while True:
        result = api(f"{turns}/{turn}")
        if result["state"] not in ("queued", "preparing", "streaming"):
            break
        if time.monotonic() >= deadline:
            raise SystemExit(f"Turn {turn} timed out. Provider charges may still apply.")
        time.sleep(0.2)

    if result["state"] != "completed":
        raise SystemExit(f"Turn {turn} {result['state']}: {result['terminal_cause']}")
    page = api("/usage/requests" + query)
    attempts = [item for item in page["items"] if item["turn_id"] == turn]
    if page["next_cursor"] or len(attempts) != 1 or attempts[0]["purpose"] != "generation":
        raise SystemExit(f"Unexpected retries or summaries on turn {number}. Stopping.")
    row = attempts[0]
    if row["missing_usage"] or row["cost_basis"] != "provider_usage" or row["missing_cost"]:
        raise SystemExit(f"Cannot price turn {number} from reported usage: {row}")
    if any(result[k] != row[k] for k in ("input_tokens", "output_tokens")):
        raise SystemExit("Turn and usage ledger disagree.")
    return row, result["output"].strip() == "OK"


def measure(api, turns, query, count, report):
    rows = []
    print("Turn   Input   Change   Cached   Output   Turn USD    Running USD")
    for number in range(1, count + 1):
        row, replied_ok = run_turn(api, turns, query, number)
        rows.append(row)
        totals = api("/usage" + query)
        for field in ("input_tokens", "output_tokens", "estimated_cost_usd"):
            if not math.isclose(sum(r[field] for r in rows), totals[field], abs_tol=1e-12):
                raise SystemExit(f"Ledger and session totals disagree for {field}.")
        if totals["requests"] != number:
            raise SystemExit("Unexpected request count. Stopping.")
        delta = row["input_tokens"] - rows[-2]["input_tokens"] if number > 1 else 0
        running = totals["estimated_cost_usd"]
        record = {
            "turn": number, "input_change": delta, "replied_ok": replied_ok,
            "cumulative_input": totals["input_tokens"],
            "cumulative_output": totals["output_tokens"],
            "cumulative_usd": f"{running:.9f}", **row,
        }
        if number == 1:
            writer = csv.DictWriter(report, fieldnames=record.keys())
            writer.writeheader()
        writer.writerow(record)
        report.flush()
        cached = row["cached_input_tokens"]
        print(f"{number:4} {row['input_tokens']:7} {delta:+8} "
              f"{cached if cached is not None else '?':>8} {row['output_tokens']:8} "
              f"{row['estimated_cost_usd']:10.8f} {running:14.8f}", flush=True)
        if not replied_ok:
            print("Reply differed from OK. The output length may affect later turns.")
        if running >= STOP_USD:
            print(f"Reached the USD {STOP_USD:.2f} stop threshold.")
            break

    first, last = rows[0], rows[-1]
    print(f"First to last input: {first['input_tokens']} to {last['input_tokens']} tokens.")
    print(f"Session: {totals['input_tokens']} input + {totals['output_tokens']} output "
          f"tokens, USD {running:.9f} estimated.")
    baseline = first["estimated_cost_usd"] * len(rows)
    if baseline:
        print(f"Total cost was {running / baseline:.2f}x the cost of repeating turn 1 "
              "in fresh sessions (extrapolated).")


def run(args, home):
    command = [str(BINARY), "--home", str(home)]

    def cli(*parts):
        return subprocess.check_output(command + list(parts), text=True).strip()

    cli("init")
    token = cli("api", "token", "create")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    config = home / "config.toml"
    contents = config.read_text()
    if "127.0.0.1:8765" not in contents:
        raise SystemExit("Unexpected Ethos configuration.")
    config.write_text(contents.replace("127.0.0.1:8765", f"127.0.0.1:{port}"))
    client = build_opener(ProxyHandler({}))

    def api(path, body=None, key=None):
        headers = {"Authorization": "Bearer " + token, "Content-Type": "application/json"}
        if key:
            headers["Idempotency-Key"] = key
        data = None if body is None else json.dumps(body).encode()
        request = Request(f"http://127.0.0.1:{port}/v1{path}", data, headers)
        try:
            with client.open(request, timeout=15) as response:
                return json.load(response)
        except HTTPError as error:
            raise SystemExit(f"Ethos HTTP {error.code}: {error.read().decode()}") from None

    print(f"{MODEL}, {args.turns} turns, {OUTPUT_CAP} output tokens maximum per turn.")
    if args.live:
        print(f"Paid run. Stops after a turn reaches USD {STOP_USD:.2f} cumulative estimated cost.")
        install_key(home)
    with (home / "test.log").open("w") as log:
        daemon = subprocess.Popen(command + ["run"], stdout=log, stderr=log)
        try:
            for _ in range(300):
                if daemon.poll() is not None:
                    raise SystemExit("Ethos exited during startup.")
                try:
                    if api("/health")["status"]["ready"]:
                        break
                except URLError:
                    pass
                time.sleep(0.1)
            else:
                raise SystemExit("Ethos readiness timed out.")
            turns, query = start_session(api)
            info = json.loads(cli("model", "inspect", MODEL))
            if info["pricing_selection"] == "unknown" or api("/usage" + query)["requests"]:
                raise SystemExit("Missing pricing or nonempty ledger. No turn sent.")
            if not args.live:
                print("Dry run passed. No model requests sent. Use --live to begin.")
                return
            report_path = args.csv or ROOT / "target" / f"usage-{time.time_ns()}.csv"
            with report_path.open("x", newline="") as report:
                print(f"Report: {report_path}", flush=True)
                measure(api, turns, query, args.turns, report)
        finally:
            if daemon.poll() is None:
                daemon.terminate()
                try:
                    daemon.wait(35)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                    daemon.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", help="submit paid OpenAI requests")
    parser.add_argument("--turns", type=int, default=10, help="2 to 50 turns (default 10)")
    parser.add_argument("--csv", type=Path, help="new CSV file (default target/usage-*.csv)")
    args = parser.parse_args()
    if not 2 <= args.turns <= 50:
        parser.error("--turns must be between 2 and 50")
    if not BINARY.is_file():
        parser.error("Run cargo build --workspace --release --locked first")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="ethos-usage-", dir="/tmp") as directory:
        run(args, Path(directory) / "home")
