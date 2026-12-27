"""Stack MCP server, one JSON-RPC message per line over stdio."""

import argparse
import json
import sys
from urllib.parse import urlencode

from local_api import request

TOOLS = {
    "list": ("List tasks without claiming them", "", "project"),
    "history": ("Read task events in commit order", "", "project id"),
    "add": ("Enqueue a task", "project title", "priority"),
    "next": (
        "Claim one task only when explicitly instructed. Save its lease.",
        "project agent",
        "ttl",
    ),
    "heartbeat": ("Renew this session's lease", "id agent lease", ""),
    "done": ("Complete verified work owned by this session", "id agent lease", ""),
    "release": ("Return this session's unfinished task", "id agent lease", ""),
}


def schema(name):
    description, required, optional = TOOLS[name]
    return {
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "required": required.split(),
            "additionalProperties": False,
            "properties": {
                key: {
                    "type": "integer" if key in ("id", "priority", "ttl") else "string"
                }
                for key in (required + " " + optional).split()
            },
        },
    }


def invoke(port, name, args):
    spec = schema(name)["inputSchema"]
    if not isinstance(args, dict) or not set(spec["required"]) <= args.keys():
        raise ValueError("Missing arguments")
    for key, value in args.items():
        field = spec["properties"].get(key)
        if not field or type(value) is not (int if field["type"] == "integer" else str):
            raise ValueError("Invalid tool arguments")
    if name in ("list", "history"):
        return request(
            port, ("/tasks" if name == "list" else "/history") + "?" + urlencode(args)
        )
    if name in ("next", "add"):
        return request(port, "/next" if name == "next" else "/tasks", args)
    return request(port, f"/tasks/{args.pop('id')}/{name}", args)


def dispatch(port, message):
    if (
        not isinstance(message, dict)
        or message.get("jsonrpc") != "2.0"
        or not isinstance(message.get("method"), str)
    ):
        return {"id": None, "error": {"code": -32600, "message": "Invalid Request"}}
    if "id" not in message:
        return None
    reply = {"id": message["id"]}
    method = message["method"]
    params = message.get("params", {})
    if method == "initialize":
        reply["result"] = {
            "protocolVersion": "2025-06-18",
            "serverInfo": {"name": "stackq", "version": "0.1.0"},
            "capabilities": {"tools": {}},
        }
    elif method == "ping":
        reply["result"] = {}
    elif method == "tools/list":
        reply["result"] = {"tools": [schema(name) for name in TOOLS]}
    elif method == "tools/call":
        if (
            not isinstance(params, dict)
            or not isinstance(params.get("name"), str)
            or params["name"] not in TOOLS
        ):
            reply["error"] = {"code": -32602, "message": "Unknown tool"}
        else:
            try:
                text = json.dumps(
                    invoke(port, params["name"], params.get("arguments", {}))
                )
                failed = False
            except (OSError, ValueError) as error:
                text, failed = str(error), True
            reply["result"] = {
                "content": [{"type": "text", "text": text}],
                "isError": failed,
            }
    else:
        reply["error"] = {"code": -32601, "message": "Method not found"}
    return reply


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=7878)
    port = parser.parse_args().port
    for line in sys.stdin:
        try:
            response = dispatch(port, json.loads(line))
        except json.JSONDecodeError:
            response = {"id": None, "error": {"code": -32700, "message": "Parse error"}}
        if response is not None:
            print(json.dumps({"jsonrpc": "2.0", **response}), flush=True)
