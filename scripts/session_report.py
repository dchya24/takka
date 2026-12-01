#!/usr/bin/env python3
"""Summarise an agent session so runs can be compared.

Reads these formats:
  * takka checkpoint   ~/.config/takka/sessions/<id>.jsonl   (format v3)
  * takka legacy       ~/.config/takka/sessions/<id>.json    (format v1/v2)
  * pi session log     ~/.pi/agent/sessions/<cwd>/<ts>_<id>.jsonl

Usage:
  scripts/session_report.py FILE [FILE ...]
  scripts/session_report.py --list takka|pi [--grep TEXT]

Reports tool-call counts, repeated calls (same tool + same arguments),
repeated reads of one file, every shell command, token usage and reasoning
("thinking") when the format records it, and wall-clock time.
Standard library only; nothing is written.
"""
import argparse
import collections
import datetime as dt
import glob
import json
import os
import sys

READ_TOOLS = {"read_file", "read", "cat"}
SHELL_TOOLS = {"run_command", "bash"}


def parse_ts(value):
    if value is None:
        return None
    if isinstance(value, (int, float)):
        return dt.datetime.fromtimestamp(value / 1000, dt.timezone.utc)
    try:
        return dt.datetime.fromisoformat(str(value).replace("Z", "+00:00"))
    except ValueError:
        return None


def loads_args(raw):
    if isinstance(raw, dict):
        return raw
    try:
        value = json.loads(raw)
        return value if isinstance(value, dict) else {"_": value}
    except (TypeError, ValueError):
        return {"_raw": raw}


def read_takka_document(path):
    """Return (header dict, messages list) for a takka session file."""
    if path.endswith(".jsonl"):
        header, messages = {}, []
        for line in open(path):
            if not line.strip():
                continue
            row = json.loads(line)
            if row.get("type") == "session":
                header = row
            elif row.get("type") == "message":
                messages.append(row["message"])
        return header, messages
    data = json.load(open(path))
    return data, data.get("messages", [])


def load_takka(path):
    data, messages = read_takka_document(path)
    s = {
        "format": "takka",
        "id": data.get("session_id"),
        "model": data.get("model"),
        "state": data.get("state"),
        "cost_usd": data.get("session_cost_usd"),
        "calls": [],
        "steps": 0,
        "usage": collections.Counter(),
        "thinking_blocks": 0,
        "reasoning_tokens": 0,
        "first_user": "",
        "final_text": "",
        "times": [],
        "denied": 0,
        "api_ms": 0,
        "recorded_calls": 0,
        "format_version": data.get("version"),
    }
    for m in messages:
        role = (m.get("role") or {}).get("type")
        ts = parse_ts(m.get("timestamp"))
        if ts:
            s["times"].append(ts)
        meta = m.get("metadata") or {}
        if role == "user" and not s["first_user"]:
            s["first_user"] = m.get("content") or ""
        elif role == "assistant":
            calls = meta.get("tool_calls") or []
            if calls:
                s["steps"] += 1
            for tc in calls:
                fn = tc.get("function", {})
                s["calls"].append((fn.get("name"), loads_args(fn.get("arguments"))))
            if m.get("content"):
                s["final_text"] = m["content"]
            usage = meta.get("usage")
            if usage:
                s["recorded_calls"] += 1
                s["usage"]["input"] += usage.get("prompt_tokens") or 0
                s["usage"]["output"] += usage.get("completion_tokens") or 0
                s["usage"]["cacheRead"] += usage.get("cache_read_input_tokens") or 0
                s["usage"]["reasoning"] += usage.get("reasoning_tokens") or 0
                s["reasoning_tokens"] += usage.get("reasoning_tokens") or 0
            if meta.get("reasoning"):
                s["thinking_blocks"] += 1
            s["api_ms"] += meta.get("duration_ms") or 0
        elif role == "tool":
            if "Confirmation denied" in (m.get("content") or ""):
                s["denied"] += 1
    return s


def load_pi(path):
    rows = [json.loads(line) for line in open(path) if line.strip()]
    s = {
        "format": "pi",
        "id": None,
        "model": None,
        "state": None,
        "cost_usd": 0.0,
        "calls": [],
        "steps": 0,
        "usage": collections.Counter(),
        "thinking_blocks": 0,
        "reasoning_tokens": 0,
        "first_user": "",
        "final_text": "",
        "times": [],
        "denied": 0,
        "api_ms": 0,
        "thinking_level": None,
        "system_chars": 0,
    }
    for r in rows:
        ts = parse_ts(r.get("timestamp"))
        if ts:
            s["times"].append(ts)
        if r.get("type") == "session":
            s["id"] = r.get("id")
        elif r.get("type") == "model_change":
            s["model"] = r.get("modelId")
        elif r.get("type") == "message":
            m = r["message"]
            role = m.get("role")
            content = m.get("content")
            if role == "system":
                sections = m.get("sections") or {}
                s["system_chars"] = sum(len(str(v)) for v in sections.values()) or len(str(content))
            elif role == "user" and not s["first_user"]:
                s["first_user"] = "".join(
                    b.get("text", "") for b in content if isinstance(b, dict)
                ) if isinstance(content, list) else str(content)
            elif role == "assistant":
                s["thinking_level"] = m.get("thinkingLevel", s["thinking_level"])
                s["api_ms"] += m.get("durationMs") or 0
                usage = m.get("usage") or {}
                for key in ("input", "output", "cacheRead", "reasoning", "totalTokens"):
                    s["usage"][key] += usage.get(key) or 0
                s["reasoning_tokens"] += usage.get("reasoning") or 0
                had_call = False
                text = ""
                for block in content if isinstance(content, list) else []:
                    kind = block.get("type")
                    if kind == "thinking":
                        s["thinking_blocks"] += 1
                    elif kind == "toolCall":
                        had_call = True
                        s["calls"].append((block.get("name"), loads_args(block.get("arguments"))))
                    elif kind == "text":
                        text += block.get("text", "")
                if had_call:
                    s["steps"] += 1
                if text:
                    s["final_text"] = text
            elif role == "toolResult":
                pass
    return s


def load(path):
    if path.endswith(".jsonl"):
        with open(path) as f:
            first = json.loads(f.readline() or "{}")
        # takka headers carry `session_id`; pi headers carry `id` + `cwd`.
        return load_takka(path) if "session_id" in first else load_pi(path)
    return load_takka(path)


def target_of(name, args):
    """The thing a call acts on, for spotting repeats."""
    if name in SHELL_TOOLS:
        return args.get("command", "")
    return args.get("path") or args.get("file_path") or args.get("pattern") or json.dumps(args, sort_keys=True)


def report(path):
    s = load(path)
    out = []
    p = out.append
    p(f"== {os.path.basename(path)}  [{s['format']}]")
    p(f"task      : {s['first_user'][:80]!r}")
    p(f"model     : {s['model']}   state: {s['state']}   thinking-level: {s.get('thinking_level')}")
    times = [t for t in s["times"] if t]
    if len(times) > 1:
        p(f"wall time : {(max(times) - min(times)).total_seconds():.0f}s")
    p(f"steps     : {s['steps']} assistant turns with tool calls, {len(s['calls'])} tool calls")
    by_tool = collections.Counter(name for name, _ in s["calls"])
    p("by tool   : " + ", ".join(f"{k}={v}" for k, v in by_tool.most_common()))

    repeats = collections.Counter((n, target_of(n, a)) for n, a in s["calls"])
    dup = [(k, v) for k, v in repeats.items() if v > 1]
    p(f"identical repeated calls: {sum(v - 1 for _, v in dup)}")
    for (name, target), v in dup[:8]:
        p(f"    x{v} {name}: {str(target)[:90]}")

    reads = collections.Counter(
        args.get("path") or args.get("file_path")
        for name, args in s["calls"]
        if name in READ_TOOLS
    )
    reread = [(k, v) for k, v in reads.items() if k and v > 1]
    p(f"files read more than once: {len(reread)}")
    for path_, v in sorted(reread, key=lambda x: -x[1])[:8]:
        p(f"    x{v} {path_}")

    shell = [target_of(n, a) for n, a in s["calls"] if n in SHELL_TOOLS]
    p(f"shell commands: {len(shell)}" + (f", denied: {s['denied']}" if s["denied"] else ""))
    for c in shell[:25]:
        p("    $ " + c.replace("\n", " ⏎ ")[:110])
    if len(shell) > 25:
        p(f"    … {len(shell) - 25} more")

    u = s["usage"]
    if u and (u["input"] or u["output"] or u["cacheRead"]):
        p(f"tokens    : input {u['input']}, cache-read {u['cacheRead']}, output {u['output']} "
          f"(reasoning {u['reasoning']} of the output)")
        extra = f"   system prompt: {s['system_chars']} chars" if s.get("system_chars") else ""
        p(f"api time  : {s['api_ms'] / 1000:.0f}s{extra}")
    else:
        p("tokens    : not recorded (session predates usage logging, or the provider sent none)")
    p(f"thinking  : {s['thinking_blocks']} messages with reasoning, {s['reasoning_tokens']} reasoning tokens")
    if s["cost_usd"]:
        p(f"cost      : ${s['cost_usd']:.4f}")
    p(f"final text: {len(s['final_text'])} chars")
    return "\n".join(out)


def list_sessions(kind, needle):
    if kind == "takka":
        root = os.path.expanduser("~/.config/takka/sessions/")
        files = glob.glob(root + "*.jsonl") + glob.glob(root + "*.json")
    else:
        files = glob.glob(os.path.expanduser("~/.pi/agent/sessions/*/*.jsonl"))
    for f in sorted(files, key=os.path.getmtime, reverse=True)[:40]:
        try:
            task = load(f)["first_user"]
        except Exception:  # noqa: BLE001 - listing must survive odd files
            task = "?"
        if needle and needle.lower() not in task.lower():
            continue
        when = dt.datetime.fromtimestamp(os.path.getmtime(f)).strftime("%Y-%m-%d %H:%M")
        print(f"{when}  {f}\n            {task[:70]!r}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("files", nargs="*")
    ap.add_argument("--list", choices=["takka", "pi"])
    ap.add_argument("--grep", default="")
    args = ap.parse_args()
    if args.list:
        list_sessions(args.list, args.grep)
        return
    if not args.files:
        ap.error("give session files or --list")
    for f in args.files:
        print(report(f))
        print()


if __name__ == "__main__":
    sys.exit(main())
