"""Integration with isolated search and collection, rotating scratch and bounded reader admission."""
from pathlib import Path
import tempfile
import runpy
import json
import sys
import subprocess
import time
from hashlib import sha256

HERE = Path(__file__).parent
rt = runpy.run_path(str(HERE / 'runtime.py'))
capture = runpy.run_path(str(HERE / 'ram_bootstrap.py'))['capture']


def exercise(binary, root, *, exact=False):
    root.mkdir()
    (root/'sift.id').write_text('trial-21')
    common = [binary, '--dir', root, '--ram-mib', '128']
    options = ['--no-crawl', '--no-seed', '--rank-interval-secs', '0',
               '--maintenance-interval-secs', '0', '--snapshot-interval', '1h']

    def call(*args, data=b''):
        return json.loads(subprocess.check_output([*common,*args],input=data,timeout=30,env=rt['ENV']))

    def insert(n):
        return call('--staged','import','-','--format','wet',
                    data=capture(str(n),f'Corundum deposits\nStellar cartography series {n}.'))

    def publish():
        return call('--swap-workspace','64KiB','atlas','refresh')

    call('--balanced','--snapshot-swap',*(['--exact-phrases'] if exact else []),'--ram-bootstrap','--staged','--max-storage','24MiB',
         'import','-','--format','wet',data=capture('0','Orchid\nFieldwork in mountains'))
    common.extend(['--store-id','trial-21'])
    service = [*common, '--balanced', '--snapshot-swap']
    for i in range(1,4):
        assert insert(i)['indexed']==1
        assert publish()['compiled_documents']==1
        stats=call('stats')
        assert stats['volume']['workspace_bytes']==65536
        assert stats['bytes']>=stats['atlas_published_bytes']+65536
        assert call('check')['draft_documents']==i+1
    # The reader must refuse a snapshot that cannot be admitted.
    low=subprocess.run([*service,'--emergency-read-only','--reader-limit','1',
                        '--bind',f'127.0.0.1:{rt["free_port"]()}'],capture_output=True,timeout=10)
    assert low.returncode>0 and b'--reader-limit' in low.stderr, low.stderr
    # On a shared port only the independent reader should bind a listener.
    with rt['server'](service,'--emergency-read-only','--reader-limit','32MiB') as get:
        def visible():
            return [r['url'] for r in get('/api/search?q=corundum&lexical=true')['results']]
        assert len(visible())==3
        proc=subprocess.Popen([*service,*options,'--collector-only','--swap-workspace','64KiB'],
                              env=rt['ENV'],stdout=subprocess.PIPE,stderr=subprocess.PIPE)
        try:
            rt['wait_until'](get,lambda s:(s.get('runtime') or {}).get('running'),'collector',8)
            assert insert(4)['indexed']==1
            rt['wait_until'](get,lambda s:s['atlas_reader']['documents']==5,'live refresh',8)
            assert len(visible())==4
            proc.kill()
            proc.wait(timeout=10)
            assert len(visible())==4
            assert call('remove','https://example.test/1')['removed']
            assert len(visible())==3 and 'https://example.test/1' not in visible()
        finally:
            if proc.poll() is None: proc.kill()
            proc.communicate(timeout=10)
    call('--compact-atlas','atlas','refresh')
    verified=call('check')
    assert verified['draft_documents']==4
    return dict(binary_sha256=sha256(binary.read_bytes()).hexdigest(),rotations=3,
                workspace_bytes=65536,reader_admission=True,collector_kill=True,
                withdrawal_masked=True,identity=verified['draft_identity'])


if __name__=='__main__':
    with tempfile.TemporaryDirectory() as work:
        print(json.dumps(exercise(Path(sys.argv[1]).resolve(strict=True),Path(work)/'db')))
