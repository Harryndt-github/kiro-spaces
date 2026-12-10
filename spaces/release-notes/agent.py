"""Minimal process agent: prompt on stdin, answer on stdout."""
import sys

text = sys.stdin.read().strip()
items = [l.strip(" -*•\t") for l in text.splitlines() if l.strip(" -*•\t")]
print("## Release notes\n")
for item in items or [text]:
    print(f"- {item[0].upper() + item[1:] if item else item}")
