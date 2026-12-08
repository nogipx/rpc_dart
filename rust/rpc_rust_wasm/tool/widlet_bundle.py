# SPDX-FileCopyrightText: 2026 Karim "nogipx" Mamatkazin <nogipx@gmail.com>
# SPDX-License-Identifier: MIT
"""Package a Rust cdylib exporting start_rpc for WidletWasmBundle.fromBytes."""
import argparse
from pathlib import Path
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wasm", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--wasm-bindgen", default="wasm-bindgen")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        subprocess.run(
            [args.wasm_bindgen, str(args.wasm), "--target", "no-modules",
             "--out-name", "guest", "--no-typescript", "--out-dir", work],
            check=True,
        )
        generated = Path(work)
        glue = (generated / "guest.js").read_text()
        tool_dir = Path(__file__).parent
        codecs = (tool_dir / "widlet_utf8.js").read_text()
        loader = (tool_dir / "widlet_loader.js").read_text()
        args.out.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(generated / "guest_bg.wasm", args.out / "guest.wasm")
        bindings = "const widletGuestBindings = (() => {\n" + codecs + "\n" + glue
        (args.out / "guest.mjs").write_text(bindings + "\nreturn wasm_bindgen;\n})();\n" + loader)


if __name__ == "__main__":
    main()
