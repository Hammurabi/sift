"""Exercise the benchmark pipes offline, including prefix imports on Windows."""
import hashlib
import io
import os
from pathlib import Path
import runpy
import subprocess
import sys
from unittest.mock import patch


class Response(io.BytesIO):
    def getheader(self, key, default):
        assert key == "Content-Length"
        return str(len(DATA))


DATA = os.urandom(2 * 1024 * 1024)
POPEN = subprocess.Popen
READER = """
import hashlib, json, sys
limit = int(sys.argv[1])
data = sys.stdin.buffer.read(limit)
if len(data) == limit:
    print(json.dumps(dict(stop="limit", submitted=limit, digest=hashlib.sha256(data).hexdigest())))
elif len(data) == int(sys.argv[2]):
    print(json.dumps(dict(stop="complete", submitted=len(data), digest=hashlib.sha256(data).hexdigest())))
"""


def reader(args, **kwargs):
    assert args[1] == "--dir" and args[3:9] == ["import", "-", "--format", "wet", "--tier", "auto"]
    return POPEN([sys.executable, "-I", "-c", READER, args[-1], str(len(DATA))], **kwargs)


def main():
    stream = runpy.run_path(str(Path(__file__).with_name("web.py")))["stream"]
    with patch.object(subprocess, "Popen", reader):
        for limit in (503, 65536, 319914, len(DATA) + 1):
            response = Response(DATA)
            stream.__globals__["open_object"] = lambda: (io.BytesIO(), response)
            result = stream(["a", "b"], ["first", "second"], limit, os.environ.copy())
            assert result[0] == result[1] and response.closed
            assert result[0]["digest"] == hashlib.sha256(DATA[:limit]).hexdigest()
        response = Response(DATA[:-10])
        try:
            stream(["a"], ["first"], len(DATA) + 1, os.environ.copy())
        except EOFError:
            assert response.closed
        else:
            raise AssertionError("truncated response succeeded")
    print("Identical full and prefix streams. Truncated input rejected.")


if __name__ == "__main__":
    main()
