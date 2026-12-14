import json
import sys

episode = json.load(sys.stdin)
reply = next(
    (
        message.get("content")
        for message in reversed(episode["messages"])
        if message.get("role") == "assistant"
    ),
    None,
)
passed = isinstance(reply, str) and "basic excludes audit logs" in reply.lower()
print(
    json.dumps(
        {"passed": passed, "detail": "Reason present" if passed else "Reason missing"}
    )
)
