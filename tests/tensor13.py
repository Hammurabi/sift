"""Offline cross-process tests for the Rust companion index and normal store."""
import json
import math
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def words(s):
    return re.findall(r"\w+",s.lower())


def reference(texts, q, phrase=False, lucene=False):
    terms = words(q)
    rows = [words(text) for text in texts]
    avg = sum(map(len,rows))/len(rows)
    scores = {}
    for term in sorted(set(terms)):
        df = sum(term in row for row in rows)
        r = (len(rows)-df+0.5)/(df+0.5)
        idf = math.log1p(r) if lucene else (math.log(r) if r>1 else 1e-6)
        for i,row in enumerate(rows):
            tf = row.count(term)
            if not tf:
                continue
            if phrase and not any(row[p:p+len(terms)]==terms for p in range(len(row))):
                continue
            scores[i]=scores.get(i,0)+idf*(tf*2.2/(tf+1.2*(.25+.75*len(row)/avg)))
    return sorted(scores,key=lambda d:(-scores[d],d))[:10]


def test(root,exe):
    env={k:v for k,v in os.environ.items() if not k.startswith('SIFT_')}
    def call(store,*cmd,fail=False,extra=None):
        p=subprocess.run([exe,'--dir',root/store,*cmd],capture_output=True,env=env|(extra or {}),
                         encoding='utf8',timeout=90)
        if fail:
            assert p.returncode!=0,cmd
            return
        assert p.returncode==0,(cmd,p.stderr)
        return json.loads(p.stdout)
    source=root/'input.jsonl'
    texts=[f"Page {i} " + ('alpha '*((i%5)+1)) + ('beta gamma ' if i%3==0 else 'gamma beta ')
           + ('red red dog ' if i%2 else 'red dog red ') + 'word '*30 + 'École، ضوء نجم بعيد.'
           for i in range(151)]
    texts+=['', '—  ','A\tb\nsomething\x00Else', 'red '*31+'dog red', 'blue blue blue', 'ß ẞ مرحبًا']
    def write(items):
        source.write_text(''.join(json.dumps(dict(url=f'https://sift.test/{i}',title=f'Page {i}',text=t))+'\n'
                                  for i,t in enumerate(items)),encoding='utf8')
    write(texts)
    qs=['alpha beta','beta gamma alpha','word dog','red red dog','dog red','ضوء نجم','OOV',
        'blue blue', '0 44','page 12']
    query_file=root/'queries.txt'
    query_file.write_text('\n'.join(qs),encoding='utf8')
    for bits in (0,4,255):
        name='tensor'+str(bits)
        lucene=bits==255
        opts=['--lucene-idf','--hot-entries','17'] if lucene else ['--pair-bytes','2048']
        r=call(name,'tensor','build',source,'--steps','1000','--bits',str(bits),'--keep','3',*opts)
        assert r['verified_bodies']==len(texts)
        assert r['bytes']==(root/name/'tensor.sft').stat().st_size
        assert not r['geometry_selected'] or r['proposed_order_bytes']<r['source_order_bytes']
        assert not lucene or r['snapshot']['hot_postings']==17
        call(name,'tensor','build',source,fail=True)
        assert call(name,'tensor','check')['integrity']=='ok'
        for i in (0,5,50,151,152,153,154,155,156):
            assert call(name,'tensor','read',str(i))['text']==texts[i]
        for q in qs:
            for phrase in (False,True):
                flag=['--phrase'] if phrase else []
                hits=call(name,'tensor','search',q,'--text',*flag)['results']
                expected=reference(texts,q,phrase,lucene)
                assert [h['id'] for h in hits]==expected,(bits,q,phrase,expected,[h['id'] for h in hits])
                assert all(h['text']==texts[h['id']] for h in hits)
        for b in (2,4,6,8,12,16):
            audit=call(name,'tensor','audit',query_file,'--score-bits',str(b))
            assert audit['queries']==len(qs) and audit['hot_shared']==sorted(audit['hot_shared'])
        call(name,'tensor','search','alpha','--phrase','--hot-only',fail=True)
        call(name,'tensor','search','alpha','--score-bits','4',fail=True)
        p=root/name/'tensor.sft'
        data=bytearray(p.read_bytes())
        data[len(data)//2]^=1
        p.write_bytes(data)
        call(name,'tensor','check',fail=True)
    write(texts[:150])
    extra={'SIFT_GROUP_TRIAL':'1','SIFT_GEOMETRY':'1'}
    call('full','import',source,'--tier','full',extra=extra)
    call('full','pack',extra=extra)
    assert call('full','check')['integrity']=='ok'
    call('mirror','tensor','build',root/'full','--bits','3')
    assert call('mirror','tensor','check')['snapshot']['documents']==150
    call('full','tensor','build',source,fail=True)
    part=call('part','tensor','build',root/'full','--source-offset','16','--source-count','9')
    assert part['verified_bodies']==9 and call('part','tensor','read','0')['text']==texts[16]
    call('partial','tensor','build',source,'--source-offset','1',fail=True)
    call('partial','tensor','build',root/'full','--source-offset','150',fail=True)
    call('compact','--impact','import',source,extra={'SIFT_IMPACT_EXACT':'1'}|extra)
    call('compact','pack',extra=extra)
    assert call('compact','check')['integrity']=='ok'
    before=call('compact','search','alpha','--lexical','--evidence-only')
    result=call('compact','champions',root/'full','--terms','100','--keep','16')
    assert result['postings']>0
    use={'SIFT_CHAMPIONS':'1'}
    after=call('compact','search','alpha','--lexical','--evidence-only',extra=use)
    assert [r['url'] for r in before['results']]==[r['url'] for r in after['results']]
    page=call('compact','search','alpha','--lexical',extra=use)
    assert len(page['results'])==10
    removed=page['results'][0]['url']
    call('compact','remove',removed)
    assert removed not in [r['url'] for r in call('compact','search','alpha','--lexical',extra=use)['results']]
    call('compact','champions',root/'full',fail=True)
    assert call('compact','check')['integrity']=='ok'
    # Real CLI and model files. The rare, late single-letter term costs
    # more per gain than any mixed alphanumeric token, so it is dropped.
    def train(name,*args):
        tool=Path(__file__).resolve().parents[1]/'tools'/name
        p=subprocess.run([sys.executable,'-I',tool,*args],env=env,capture_output=True,timeout=150)
        assert p.returncode==0,(name,p.stderr)
        return json.loads(p.stdout)

    vec=[1.0 if i%3==0 else -1.0 for i in range(128)]
    pages=[dict(url=f'https://fixture.example/doc{i}',title=f'Case {i}',
                text=f'archive disk{i} '+('red ' if i%2 else 'blue ')+
                    ' '.join(f'v{j}' for j in range(100))+(' z' if i<4 else ''),
                embedding=vec) for i in range(32)]
    def emit(file,items):
        file.write_text(''.join(json.dumps(item)+'\n' for item in items),encoding='utf8')
    emit(source,pages)
    call('teacher','import',source,'--tier','full')
    call('teacher','pack')
    call('student','--impact','--premium-percent','0','import',source,
         extra={'SIFT_IMPACT_EXACT':'1','SIFT_IMPACT_POSTINGS_BYTES':'32'})
    call('student','pack')
    def urls(store,query,flags=None):
        return [r['url'] for r in call(store,'search','--lexical','--',query,extra=flags)['results']]
    expected=urls('teacher','z')
    assert len(expected)==4 and not urls('student','z')
    call('student','champions',root/'teacher','--terms','256')
    assert urls('student','z',use)==expected
    for q in ['z OR z','z site:fixture.example','"z"','z -red','z AND archive']:
        assert urls('student',q,use)==urls('student',q),q
    result=call('student','champions',root/'teacher','--terms','256','--reference-scores')
    assert result['reference_scores'] and urls('student','z',use)==expected
    for q in ['intitle:case','inurl:fixture','archive','red OR blue']:
        assert urls('student',q,use)==urls('teacher',q),q
    result=call('student','champions',root/'teacher','--terms','256','--reference-scores',
                '--membership-bytes','65536')
    assert result['membership_terms']>0 and result['membership_bytes']<=65536
    for q in ['z -red','z -blue','archive -z','z -blue -red','-red z','z NOT red']:
        assert urls('student',q,use)==urls('teacher',q),q
    emit(source,[pages[0]|{'title':'Updated title'},*pages[1:]])
    call('mismatch','import',source,'--tier','full')
    call('mismatch','pack')
    call('student','champions',root/'mismatch',fail=True)
    assert urls('student','z',use)==expected
    emit(source,pages)
    training,holdout=root/'train.txt',root/'test.txt'
    training.write_text('red\narchive\n',encoding='utf8')
    holdout.write_text('blue\n',encoding='utf8')
    utility=root/'utility.json'
    stats=train('impact13.py','--documents',source,'--train-queries',training,'--holdout',holdout,
                '--mean-bytes','96','--out',utility)
    assert stats['documents']==len(pages)
    call('learner','--impact','--target-page-bytes','256','import',source,
         extra={'SIFT_IMPACT_UTILITY':str(utility)})
    call('learner','pack')
    emit(training,[{'q':q,'vector':vec} for q in ('archive','red')])
    emit(holdout,[{'q':'blue','vector':vec,'grades':{pages[0]['url']:3}}])
    model=root/'confidence.json'
    report=train('confidence13.py',exe,'--dir',root/'learner','--teacher',root/'teacher',
                 '--training',training,'--holdout',holdout,'--output',model)
    assert report['supervised_hits']>0 and report['scores']['fitted']['graded_ndcg10']['queries']==1
    reply=call('learner','search','blue','--vector',json.dumps(vec),
               extra={'SIFT_FUSION':'confidence','SIFT_CONFIDENCE_MODEL':str(model)})
    assert reply['confidence']['fitted'] and reply['semantic']
    assert all('confidence_features' not in row for row in reply['results'])
    print('Independent rankings, phrase order, Unicode, snapshot corruption, CLI and full store passed.')


if __name__=='__main__':
    with tempfile.TemporaryDirectory() as tmp:
        test(Path(tmp),Path(sys.argv[1]).resolve())
