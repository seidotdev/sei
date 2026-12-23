#!/usr/bin/env python3
"""Stands between Sei, which speaks the Agent Client Protocol, and tiny-engine, which does not.

Sei starts both. Each line read here is {"sei": <a message of the protocol>} or {"engine": <a line
of the engine>}, and each line written goes to the one it names. This program decides nothing: a
question of the engine goes to Sei, and the answer goes back."""
import json, sys


def tell(who, what):
    print(json.dumps({who: what}), flush=True)


def sei(**message):
    tell("sei", {"jsonrpc": "2.0", **message})


def engine(*words):
    tell("engine", json.dumps(words))


def update(what, **fields):
    sei(method="session/update",
        params={"sessionId": session, "update": {"sessionUpdate": what, **fields}})


session = opening = prompt = None
asked = {}

for line in sys.stdin:
    line = json.loads(line)
    if "sei" in line:
        message = line["sei"]
        method, params, number = message.get("method"), message.get("params"), message.get("id")
        if method == "initialize":
            sei(id=number, result={
                "protocolVersion": 1, "agentInfo": {"name": "tiny", "version": "1.0.0"},
                "agentCapabilities": {"sessionCapabilities": {"resume": {}}}})
        elif method == "session/new":
            opening = number
            engine("begin")
        elif method == "session/resume":
            opening = number
            engine("go on", params["sessionId"])
        elif method == "session/prompt":
            prompt = number
            engine("do", "\n".join(part.get("text", "") for part in params["prompt"]))
        elif method == "session/cancel":
            engine("stop")
        elif number in asked and method is None:
            chosen = message.get("result", {}).get("outcome", {}).get("optionId")
            # A turn that is being stopped was told so already.
            if chosen:
                engine(chosen)
            del asked[number]
        elif number is not None:
            sei(id=number, error={"code": -32601, "message": "this is not known here"})
        continue

    kind, *rest = json.loads(line["engine"])
    if kind == "ready":
        session = rest[0]
        sei(id=opening, result={"sessionId": session})
    elif kind == "gone":
        sei(id=opening, error={"code": -32002, "message": "Resource not found"})
    elif kind == "says":
        update("agent_message_chunk", content={"type": "text", "text": rest[0]})
    elif kind == "may I":
        call, command = rest
        update("tool_call", toolCallId=call, title="Run a command", name="sh", kind="execute",
               status="pending", rawInput={"command": command})
        asked[call] = True
        sei(id=call, method="session/request_permission", params={
            "sessionId": session, "toolCall": {"toolCallId": call},
            "options": [{"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                        {"optionId": "no", "name": "No", "kind": "reject_once"}]})
    elif kind == "did":
        call, said = rest
        update("tool_call_update", toolCallId=call, status="failed" if said is None else "completed",
               content=[{"type": "content", "content": {"type": "text", "text": said or "-"}}])
    elif kind == "over":
        sei(id=prompt, result={"stopReason": "end_turn"})
    elif kind == "stopped":
        sei(id=prompt, result={"stopReason": "cancelled"})
    elif kind == "broke":
        sei(id=prompt, error={"code": -32603, "message": rest[0]})
