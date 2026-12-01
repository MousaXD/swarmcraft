"""Small inert Debian archives for offline release boundary tests."""
from pathlib import Path
import subprocess
import tempfile


def make_debian(package: Path, version: str, *, identity="swarm-craft", architecture="amd64"):
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        control = root / "DEBIAN"
        control.mkdir(mode=0o755)
        (control / "control").write_text(
            f"Package: {identity}\nVersion: {version}\nArchitecture: {architecture}\n"
            "Maintainer: Offline Test <fixture@example.invalid>\n"
            "Description: Inert release verification fixture; do not install\n",
            encoding="utf-8",
        )
        control.chmod(0o755)
        (control / "control").chmod(0o644)
        subprocess.run(["dpkg-deb", "--build", "--root-owner-group", str(root), str(package)],
                       check=True, stdout=subprocess.DEVNULL, timeout=30)
