"""Stage the pinned native CPython distribution for Tauri (build host Python >=3.11.5)."""
import argparse
import hashlib
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path

VERSION = '3.11.18'
RELEASE = '20261201'
TARGETS = {
    ('Windows', 'amd64'): ('x86_64-pc-windows-msvc', 'd43c7fd5ee3382cc92cdc4f7de18d075f9d8354565a7d47b2ca8d83ae0750e0d'),
    ('Linux', 'x86_64'): ('x86_64-unknown-linux-gnu', '5d3be3d499b5b68b95f06e310a1d79fddaad5012b0b657f292e649bda355b749'),
    ('Darwin', 'x86_64'): ('x86_64-apple-darwin', '245f057a5bca4900f6b169d06a22f7a740aa7eed1740ed1c04020ac0c4b87a39'),
    ('Darwin', 'arm64'): ('aarch64-apple-darwin', '653584400c79b3c1049634c07c37cf84c4068667aa9557f3e9cf3c045cd19bce'),
}
ROOT = Path(__file__).resolve().parents[1]


def verify(root):
    exe = root / ('python.exe' if sys.platform == 'win32' else 'bin/python3')
    # Reject redirects to a host installation; also exercise ensurepip, not just --version.
    check = ('import pathlib,sys; assert sys.version.split()[0] == sys.argv[1]; '
             'assert pathlib.Path(sys.base_prefix).samefile(sys.argv[2])')
    subprocess.run([exe, '-I', '-c', check, VERSION, root], check=True)
    with tempfile.TemporaryDirectory() as tmp:
        env = Path(tmp) / 'venv'
        subprocess.run([exe, '-I', '-m', 'venv', env], check=True)
        child = env / ('Scripts/python.exe' if sys.platform == 'win32' else 'bin/python')
        subprocess.run([child, '-I', '-c', check + '; import pip; assert sys.prefix != sys.base_prefix', VERSION, root], check=True)
    print(f'Verified CPython {VERSION}: {exe} and isolated venv with pip', flush=True)


def prepare(archive=None):
    target, digest = TARGETS[platform.system(), platform.machine().lower()]
    parent = ROOT / 'runtime'
    parent.mkdir(exist_ok=True)
    dest = parent / 'python'
    if dest.exists():
        raise SystemExit(f'{dest} already exists. Move it aside before preparing a fresh runtime.')
    with tempfile.TemporaryDirectory(dir=parent) as tmp:
        stage = Path(tmp)
        if archive is None:
            name = f'cpython-{VERSION}%2B{RELEASE}-{target}-install_only.tar.gz'
            url = f'https://github.com/astral-sh/python-build-standalone/releases/download/{RELEASE}/{name}'
            archive = stage / 'archive.tar.gz'
            # Fixed HTTPS origin and allowlisted target; the archive digest is pinned above.
            with urllib.request.urlopen(url, timeout=120) as src, archive.open('wb') as out:  # noqa: S310
                shutil.copyfileobj(src, out)
        with archive.open('rb') as src:
            if hashlib.file_digest(src, 'sha256').hexdigest() != digest:
                raise SystemExit(f'SHA-256 mismatch for {target}; refusing to extract')
            src.seek(0)
            with tarfile.open(fileobj=src, mode='r:gz') as tar:
                tar.extractall(stage, filter='data')
        verify(stage / 'python')
        (stage / 'python').rename(dest)
    print(f'Installed {target} (SHA-256 {digest}) at {dest}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--archive', type=Path, help='Offline archive; the same pinned digest is enforced')
    mode.add_argument('--verify', type=Path, help='Verify a staged or built runtime/python directory')
    args = parser.parse_args()
    if args.verify:
        verify(args.verify.resolve())
    else:
        prepare(args.archive)
