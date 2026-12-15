"""Train from a real full teacher, reject leaked holdouts and sparse teachers."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def main():
    binary = Path(sys.argv[1]).resolve(strict=True)
    tool = Path(__file__).resolve().parents[1]/"tools"/"distill.py"
    env = {k:v for k,v in os.environ.items() if not k.startswith("SIFT_")}
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        train = root/"train.txt"
        train.write_text("aurora lunar\nlunar\nالطاقة\n", encoding="utf8")
        test = root/"heldout.txt"
        test.write_text("coastal measurements\n", encoding="utf8")
        docs = root/"pages.jsonl"
        docs.write_text("\n".join(json.dumps(dict(
            url=f"https://example.org/{i}", title="Research",
            text=f"Station {i} "+("observations "*300)+name
        )) for i,name in enumerate(("aurora", "lunar", "الطاقة"))), encoding="utf8")

        def sift(name, *args):
            subprocess.run([binary, "--dir", root/name, *args], check=True, env=env,
                           stdout=subprocess.PIPE)

        def fit(name, out, allow):
            call = subprocess.run([sys.executable, "-I", tool, "--sift", binary,
                                   "--dir", root/name, "--train-queries", train,
                                   "--holdout", test, "--out", root/out],
                                  capture_output=True, env=env)
            assert (call.returncode == 0) == allow, (call.stderr, call.stdout)
            if allow:
                assert json.loads(call.stdout)["holdout_checked"]

        sift("full", "import", docs)
        sift("full", "pack")
        fit("full", "a.json", True)
        fit("full", "b.json", True)
        fit("full", "b.json", False)
        assert (root/"a.json").read_bytes() == (root/"b.json").read_bytes()
        model = json.loads((root/"a.json").read_bytes())
        assert model["terms"]["lunar"] > 0 and model["terms"]["الطاقة"] > 0
        sift("sparse", "--impact", "import", docs)
        fit("sparse", "lossy.json", False)
        test.write_text("LUNAR or aurora\n", encoding="utf8")
        fit("full", "leaky.json", False)
        assert not (root/"leaky.json").exists()
        print("DISTILL12", model["version"], len(model["terms"]), "validated terms")


if __name__ == "__main__":
    main()
