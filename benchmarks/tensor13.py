"""Reproduce the Rust tensor trials. Only aggregate data or hashes are reported.
XQuAD by Artetxe, Ruder and Yogatama, CC BY-SA 4.0, https://github.com/google-deepmind/xquad
"""
import hashlib
import json
import math
from pathlib import Path
import subprocess
import sys
import tempfile
import urllib.request

BASE = 'https://raw.githubusercontent.com/google-deepmind/xquad/7d30520c717524000f0d9d2f9c10a069acd9d285/'
HASHES = {'en':'e4c57d1c9143aaa1c5d265ba5987a65f4e69528d2a98f29d6e75019b10344f29',
          'ar':'abdabd7afed5c635d99cca0f3f0d0c9d9ed0bc77451e963c2e4e0638c29e486d'}


def dataset(lang, local):
    name=f'xquad.{lang}.json'
    if local:
        data=(local/name).read_bytes()
    else:
        with urllib.request.urlopen(BASE+name,timeout=60) as source:
            data=source.read(4<<20)
    if hashlib.sha256(data).hexdigest()!=HASHES[lang]:
        raise ValueError('XQuAD checksum mismatch')
    rows=[p for article in json.loads(data)['data'] for p in article['paragraphs']]
    questions=[(qa['question'],d) for d,row in enumerate(rows) for qa in row['qas']]
    assert len(rows)==240 and len(questions)==1190
    return rows,questions


def metrics(lists, positives):
    total=math.fsum(1/math.log2(2+hits.index(gold)) for hits,gold in zip(lists,positives,strict=True) if gold in hits)
    return dict(ndcg10=round(total/len(positives),6),
                sha256=hashlib.sha256(json.dumps(lists,separators=(',',':')).encode()).hexdigest())


def experiment(exe,lang,local):
    rows,queries=dataset(lang,local)
    gold=[d for _,d in queries]
    results={}
    with tempfile.TemporaryDirectory() as tmp:
        tmp=Path(tmp)
        src=tmp/'in.jsonl'
        src.write_text(''.join(json.dumps(dict(url=f'https://xquad.example/{d}',title='record',text=p['context']))+'\n'
                               for d,p in enumerate(rows)),encoding='utf8')
        qs=tmp/'query.txt'
        qs.write_text(''.join(' '.join(q.split())+'\n' for q,_ in queries),encoding='utf8')
        for label,bits,extra in [('rank0',0,[]),('rank4',4,[]),('auto',255,[]),
                        ('pairs',4,['--pair-bytes','2048']),('lucene_idf',0,['--lucene-idf']),
                        ('budget',0,['--hot-entries','8000'])]:
            def run(*cmd):
                return json.loads(subprocess.check_output([exe,'--dir',tmp/label,'tensor',*cmd],timeout=120))
            row=run('build',src,'--bits',str(bits),'--keep','32','--steps','1800',*extra)
            assert run('check')['integrity']=='ok'
            audit=run('audit',qs,'--include-ids')
            ref,hot=zip(*audit.pop('ranked_ids'),strict=True)
            assert len(ref)==len(gold)
            if label=='rank0':
                baseline=ref
            elif label!='lucene_idf':
                if baseline!=ref:
                    raise RuntimeError(f'ordered top-ten drift in {label}')
            audit.pop('first_100')
            audit.pop('snapshot')
            row.update(audit,exact=metrics(ref,gold),hot=metrics(hot,gold))
            results[label]=row
        print('TENSOR13 '+json.dumps(dict(lang=lang,sha256=HASHES[lang],rows=results),
                                     separators=(',',':')),flush=True)


if __name__=='__main__':
    for lang in ('en','ar'):
        experiment(Path(sys.argv[1]).resolve(),lang,Path(sys.argv[2]) if len(sys.argv)>2 else None)
