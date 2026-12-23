"""Deterministic process agents. All amounts are integer cents."""
import json
import re
import sys


def calculate(role, prompt):
    if role == "audit":
        # Only the dependency context supplies the total.
        value = int(re.search(r"^total=(-?\d+)$", prompt, re.M)[1])
    else:
        entries = re.search(r"entries=([-0-9,]+)", prompt)[1]
        value = sum(map(int, entries.split(",")))
    if role == "ledger":
        return f"total={value}"
    target = int(re.search(r"target=(-?\d+)", prompt)[1])
    delta = value - target
    return f"{'MATCH' if delta == 0 else 'CHECK'} total={value} delta={delta}"


if __name__ == "__main__":
    text = sys.stdin.read()
    try:
        answer = calculate(sys.argv[1], text)
    except (ValueError, TypeError, IndexError):
        sys.exit("Expected integer entries and a target or an upstream total")
    # Test metering with whitespace units, independent of provider tokenizers.
    print(json.dumps({"output": answer, "input_tokens": len(text.split()),
                      "output_tokens": len(answer.split())}))
