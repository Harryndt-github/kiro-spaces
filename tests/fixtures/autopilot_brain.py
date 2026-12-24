"""Scripted Autopilot brain for tests: reads the prompt on stdin, answers one action."""
import json, re, sys

p = sys.stdin.read()
url = re.search(r"^URL: (.*)$", p, re.M).group(1)
def el(pattern):
    m = re.search(r"^\[(\d+)\] .*" + pattern, p, re.M)
    return int(m.group(1)) if m else None
def say(thought, **action):
    print(json.dumps({"thought": thought, "action": action}))
    sys.exit(0)

price_only = "Find the price of" in p
if "did not allow" in p:
    say("user declined", action="done", answer="Stopped: the user declined the order.", data={"declined": True})
if url.endswith("/") and "/search" not in url:
    say("search", action="type", id=el(r'label="Search products"'), text="kettle", submit=True)
if "/search" in url:
    say("open result", action="click", id=el(r'"Steel kettle"'))
if "/product/1" in url:
    price = int(re.search(r"Price: \$(\d+)", p).group(1))
    if price_only:
        say("got it", action="done", answer=f"The kettle costs ${price}", data={"price": price})
    if "DATA SAVED SO FAR" not in p:
        say("note price", action="extract", data={"price": price})
    if "ship_to" not in p and "Answer to" not in p:
        say("need address", action="ask_user", question="Where should I ship it?")
    say("order", action="click", id=el(r'"Place order"'))
if "/order" in url:
    m = re.search(r"Order #(\d+) confirmed", p)
    say("done", action="done", answer="Ordered the kettle", data={"order": m.group(1)})
say("lost", action="fail", reason="unexpected page " + url)
