"""Exercise the demo over HTTP in an isolated working directory."""
import json
import shutil
import socket
import subprocess
import tempfile
import time
from pathlib import Path
from urllib.request import Request, urlopen

HERE = Path(__file__).resolve().parent
BINARY = HERE.parent / "target/debug/kspaces"


def main():
    with tempfile.TemporaryDirectory() as tmp:
        for name in ("local.toml", "worker.py"):
            shutil.copyfile(HERE / name, Path(tmp) / name)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            bind = f"127.0.0.1:{sock.getsockname()[1]}"
        base = "http://" + bind
        server = subprocess.Popen([BINARY, "-c", "local.toml", "serve", "--bind", bind], cwd=tmp)
        try:
            for _ in range(100):
                if server.poll() is not None:
                    raise RuntimeError("Hub stopped during startup")
                try:
                    with urlopen(base + "/healthz", timeout=1) as response:
                        assert response.read() == b"ok"
                    break
                except OSError:
                    time.sleep(0.1)
            else:
                raise TimeoutError("Hub startup timed out")
            with urlopen(base + "/demo", timeout=3) as response:
                page = response.read()
                assert b"Execution trace" in page and b"OrchestraAI" in page
            with urlopen(base + "/mark.png", timeout=3) as response:
                assert response.read(8) == b"\x89PNG\r\n\x1a\n"
            for ids, task in [
                (["ledger", "audit"], "data entries=109,790,1 then review target=899"),
                (["direct"], "data entries=109,790,1 target=899"),
            ]:
                body = json.dumps(dict(task=task, agents=ids, wait=True)).encode()
                req = Request(base + "/api/tasks", data=body, headers={"Content-Type": "application/json"})
                with urlopen(req, timeout=20) as response:
                    record = json.load(response)
                assert record["status"] == "done", record
                assert record["steps"][f"s{len(ids)}"]["output"] == "CHECK total=900 delta=1"
                assert [s["agent"] for s in record["plan"]["subtasks"]] == ids
        finally:
            server.terminate()
            server.wait(timeout=10)


if __name__ == "__main__":
    main()
