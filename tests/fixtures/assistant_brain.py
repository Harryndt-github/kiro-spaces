"""Scripted brain for the assistant test: routes chat messages, and drives
Autopilot runs through autopilot_brain.py."""
import json, os, subprocess, sys

p = sys.stdin.read()
if "front desk of OrchestraAI" in p:
    msg = p.rsplit("User's latest message:", 1)[1]
    if "kettle" in msg:
        print(json.dumps({"mode": "autopilot", "task": "Find the price of the steel kettle", "start_url": os.environ["KS_TEST_SHOP"] + "/", "say": "Opening the shop"}))
    elif "summary" in msg:
        print(json.dumps({"mode": "orchestrate", "task": "Write a summary", "say": "Asking the agents"}))
    else:
        print('{"mode":"reply","text":"Xin chào! Tôi giúp gì được?"}')
    sys.exit(0)
here = os.path.dirname(os.path.abspath(__file__))
r = subprocess.run([sys.executable, os.path.join(here, "autopilot_brain.py")], input=p, capture_output=True, text=True)
sys.stdout.write(r.stdout)
sys.exit(r.returncode)
