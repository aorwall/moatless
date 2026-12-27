#!/usr/bin/env python3
"""A stand-in Claude CLI for the steering tests.

Holds a message sent during its last answer until after the `result`, as the
real CLI does (checked against 2.1.300 to 2.1.358). Each message's text picks
what the CLI does with it. Logs every model request, as a JSON list of the
messages it answers, to `requests.jsonl` in the config dir.
"""
import json, os, queue, re, sys, threading, uuid

argv = sys.argv[1:]
config = os.environ["CLAUDE_CONFIG_DIR"]
sid = argv[argv.index("--resume") + 1] if "--resume" in argv else str(uuid.uuid4())
project = os.path.join(config, "projects", re.sub(r"[^A-Za-z0-9]", "-", os.getcwd()))
os.makedirs(project, exist_ok=True)
open(os.path.join(project, sid + ".jsonl"), "a").close()

inbox, held = queue.Queue(), []
results = 0


def send(**msg):
    print(json.dumps(msg), flush=True)


def reader():
    for line in sys.stdin:
        inbox.put(json.loads(line))
    inbox.put(None)


def receive():
    """The next frame from the harness that is not a message, which is held."""
    msg = inbox.get()
    if msg is None:
        sys.exit(0)
    if msg["type"] == "user":
        content = msg["message"]["content"]
        text = content if isinstance(content, str) else content[0]["text"]
        with open(os.path.join(config, "received"), "a") as log:
            log.write(text + "\n")
        held.append((msg.get("uuid"), text))
        report(held[-1], "queued")
        return None
    if msg["type"] == "control_request":
        request = msg["request"]
        send(type="control_response", response={"subtype": "success", "request_id": msg["request_id"], "response": {}})
        if request["subtype"] == "interrupt" and request.get("cancel_queued"):
            while held:
                report(held.pop(0), "cancelled")
        return request["subtype"]
    return msg["type"]


def wait_for(frame):
    while receive() != frame:
        pass


def wait_for_messages(count):
    while len(held) < count:
        receive()


def report(message, state):
    if message[0]:
        send(type="command_lifecycle", command_uuid=message[0], state=state, uuid="l", session_id=sid)


def take():
    """Take every held message into the conversation."""
    taken = held[:]
    held.clear()
    for message in taken:
        report(message, "started")
    return [text for _, text in taken]


def request(texts):
    with open(os.path.join(config, "requests.jsonl"), "a") as log:
        log.write(json.dumps(texts) + "\n")


def message(role, block):
    body = {"role": role, "content": [block]}
    if role == "assistant":
        body.update(id="msg", type="message", model="claude", stop_reason=None, stop_sequence=None)
        body["usage"] = {"input_tokens": 10, "output_tokens": 5}
    send(type=role, uuid="m", session_id=sid, parent_tool_use_id=None, message=body)


def tool_call(name):
    message("assistant", {"type": "tool_use", "id": "toolu_1", "name": name, "input": {}})


def tool_result():
    message("user", {"type": "tool_result", "tool_use_id": "toolu_1", "content": "ok", "is_error": False})


def result(error=None, turns=1):
    global results
    results += 1
    cost = results * 0.5
    usage = {"inputTokens": results * 10, "outputTokens": results * 5, "cacheReadInputTokens": 0,
             "cacheCreationInputTokens": 0, "webSearchRequests": 0, "costUSD": cost, "contextWindow": 200000, "maxOutputTokens": 1000}
    send(type="result", subtype="success", uuid="r", session_id=sid, duration_ms=100, duration_api_ms=100,
         is_error=bool(error), num_turns=turns, result=error or "done", total_cost_usd=cost,
         usage={"input_tokens": 10, "output_tokens": 5}, modelUsage={"claude": usage}, permission_denials=[])


def first_time(name):
    try:
        os.close(os.open(os.path.join(config, name), os.O_CREAT | os.O_EXCL))
        return True
    except FileExistsError:
        return False


def answer(texts):
    text = texts[-1]
    if text == "/cost":
        return result(turns=0)
    request(texts)
    if text == "tool":
        tool_call("Bash")
        wait_for_messages(1)
        tool_result()
        request(take())
    elif text == "question":
        wait_for_messages(1)
        tool_call("AskUserQuestion")
        send(type="control_request", request_id="q1", request={
            "subtype": "can_use_tool", "tool_name": "AskUserQuestion", "input": {"questions": []}, "tool_use_id": "toolu_1"})
        wait_for("control_response")
        tool_result()
        request(take())
    elif text == "wait":
        message("assistant", {"type": "text", "text": "working"})
        wait_for("interrupt")
        return result(turns=0)
    elif text == "overloaded once" and first_time("overloaded"):
        wait_for_messages(1)
        return result(error="API Error: 529 overloaded_error")
    elif text == "crash holding one" and first_time("crashed"):
        wait_for_messages(1)
        sys.exit(1)
    elif text == "crash once" and first_time("crashed"):
        sys.exit(1)
    if text.startswith("final answer"):
        wait_for_messages(int(text.split()[-1]))
    message("assistant", {"type": "text", "text": "answer"})
    result()
    if text.startswith("final answer, dropping"):
        while held:
            report(held.pop(0), "refused")


threading.Thread(target=reader, daemon=True).start()
wait_for("initialize")
wait_for_messages(1)
send(type="system", subtype="init", uuid="i", session_id=sid, tools=[], model="claude", mcp_servers=[],
     permissionMode="default", cwd=os.getcwd(), apiKeySource="none", slash_commands=[], output_style="default",
     skills=[], plugins=[], claude_code_version="2.1.358")
while True:
    wait_for_messages(1)
    answer(take())
