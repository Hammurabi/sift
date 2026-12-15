"""Run the same injected failures as the rolling 0.21 store using v5 positions."""
from pathlib import Path
import runpy

if __name__ == "__main__":
    suite = runpy.run_path(str(Path(__file__).with_name("fault21.py")))
    suite["FLAGS"].append("--exact-phrases")
    suite["main"]()
