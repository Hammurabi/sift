"""Stop a disposable collector in the middle of preallocation or append, then restart it."""
import json
from hashlib import sha256
from pathlib import Path
import runpy
import shutil
import signal
import subprocess
import sys
import tempfile

faults = runpy.run_path(str(Path(__file__).with_name('fault21.py')))
require = faults['require']


def killed(suite, store, mode, args, data=b''):
    env, proof = suite.inject(store, mode)
    result = subprocess.run([*suite.cli(store), *args], env=env, input=data, capture_output=True, timeout=15)
    require(proof.stat().st_size and result.returncode == -signal.SIGKILL, (mode, result.stderr, result.stdout))


def check(suite, root):
    name = '.sift-reservation-21'
    reserve = root / 'reserve'
    shutil.copytree(suite.final, reserve)
    killed(suite, reserve, 'reserve-kill',
           ['--no-crawl', '--no-seed', '--collector-only', '--recovery-reserve', '64KiB'])
    require((reserve / name / 'payload').stat().st_size == 65536, 'reserve allocation was not reached')
    require(not (reserve / '.sift-recovery-21').exists(), 'unfinished reserve visible')
    suite.provision(reserve)
    require(not (reserve / name).exists() and suite.identity(reserve, 2) == suite.after, 'reserve restart')

    spare = root / 'workspace'
    shutil.copytree(suite.pending, spare)
    killed(suite, spare, 'reserve-kill', ['--swap-workspace', '64KiB', 'atlas', 'refresh'])
    require((spare / name / 'payload').stat().st_size == 65536 and
            not (spare / '.sift-next-21').exists(), 'interrupted workspace exposed')
    require(suite.identity(spare, 2) == suite.after, 'acknowledged snapshot rolled back')
    suite.provision(spare)
    require(not (spare / name).exists(), 'workspace allocation not reclaimed')
    suite.call(spare, '--swap-workspace', '64KiB', 'atlas', 'refresh')
    require((spare / '.sift-next-21').stat().st_size == 65536, 'workspace replenishment failed')
    suite.verify_hits(spare)

    append = root / 'append'
    shutil.copytree(suite.initial, append)
    marker = append / 'atlas-live' / '.sift-append-21'
    initial = set(append.rglob('atlas.sft'))
    args = [*faults['WET'], '--publish-pages', '32']
    killed(suite, append, 'append-kill', args, faults['ADDITION'])
    require(marker.is_file() and set(append.rglob('atlas.sft')) > initial, 'append window was not reached')
    require(suite.identity(append, 1) == suite.before, 'uncommitted append made visible')
    suite.provision(append)
    require(not marker.exists() and set(append.rglob('atlas.sft')) == initial, 'append stages not reclaimed')
    for count in (1, 0):
        report = suite.call(append, *args, data=faults['ADDITION'])
        require(report['indexed'] == count and report['duplicate'] == 1-count, 'replay drift')
    require(suite.identity(append, 2) == suite.after, 'failed to replay interrupted window')
    suite.verify_hits(append)
    return dict(binary_sha256=sha256(suite.binary.read_bytes()).hexdigest(),
                reserve_restart=True, workspace_restart=True, append_restart=True,
                replay_once=True, old_identity=suite.before, final_identity=suite.after)


if __name__ == '__main__':
    with tempfile.TemporaryDirectory() as work:
        root = Path(work).resolve()
        print(json.dumps(check(faults['Fixture'](Path(sys.argv[1]).resolve(strict=True), root), root)))
