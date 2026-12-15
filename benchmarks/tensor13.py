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


def matched_fixture(exe):
    """Reuse the Java fixture. Lowercase alphanumeric body terms have the
    same analysis here, even though URL analysis differs between engines."""
    import os
    import runpy
    fixture=runpy.run_path(str(Path(__file__).parent/'suite'/'diagnostic13.py'))['fixture']
    data,n,commands,expected=fixture('mixed')
    source=[]
    for line in data.decode().splitlines():
        ident,url,title,body=line.split('\t')
        assert int(ident)==len(source)+1
        source.append(dict(url=url,title=title,text=body,timestamp=1700000000))
    result=dict(documents=n,sha256=hashlib.sha256(data).hexdigest())
    with tempfile.TemporaryDirectory() as tmp:
        tmp=Path(tmp)
        rows=tmp/'mixed.jsonl'
        rows.write_text(''.join(json.dumps(row)+'\n' for row in source),encoding='utf8')
        for label in ('stock','grouped','tensor'):
            env={k:v for k,v in os.environ.items() if not k.startswith('SIFT_')}
            if label=='grouped':
                env.update(SIFT_GEOMETRY='1',SIFT_GROUP_TRIAL='1')
            def call(*args):
                return json.loads(subprocess.check_output([exe,'--dir',tmp/label,*args],env=env,timeout=120))
            body_only=label=='tensor'
            if body_only:
                info=call('tensor','build',rows,'--bits','255','--steps','1800')
                assert call('tensor','check')['integrity']=='ok'
                entry={'bytes':info['bytes'],'resident_score_bytes':info['snapshot']['resident_score_bytes'],
                       'geometry_selected':info['geometry_selected']}
            else:
                call('import',rows,'--tier','full')
                call('pack')
                assert call('check')['integrity']=='ok'
                info=call('stats')
                assert info['documents']==n
                entry={'bytes':info['database_used_bytes'],'index_payload_bytes':info['index']['packed_payload_bytes']}
            orders=[]
            for cmd,(_,matches) in zip(commands.splitlines(),expected,strict=True):
                terms=cmd.split('\t')[2:]
                if body_only:
                    page=call('tensor','search',' '.join(terms))
                else:
                    page=call('search',' OR '.join(terms),'--lexical')
                ids=[hit['id']+int(body_only) for hit in page['results']]
                if len(set(ids))!=min(10,len(matches)) or not matches.issuperset(ids):
                    raise RuntimeError(f'{label} external ID mismatch')
                for i,hit in zip(ids,page['results'],strict=True):
                    assert source[i-1]['title']==hit['title'] and source[i-1]['url']==hit['url']
                orders.append(ids)
            if label=='stock':
                baseline=orders
            elif label=='grouped':
                assert baseline==orders
            entry['verified_probes']=len(orders)
            entry['ordered_sha256']=hashlib.sha256(json.dumps(orders,separators=(',',':')).encode()).hexdigest()
            result[label]=entry
    print('MATCH13 '+json.dumps(result,separators=(',',':')),flush=True)


if __name__=='__main__':
    matched_fixture(Path(sys.argv[1]).resolve())
    for lang in ('en','ar'):
        experiment(Path(sys.argv[1]).resolve(),lang,Path(sys.argv[2]) if len(sys.argv)>2 else None)
