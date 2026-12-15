"""Regenerate the frozen Qwen4 + SIFT storage dictionary. Python 3.12, regex==2026.11.24."""
import argparse
import base64
from functools import lru_cache
import hashlib
import json
from pathlib import Path
import runpy
import struct
import zlib
import regex

ROOT=Path(__file__).resolve().parents[1]
bench=runpy.run_path(str(ROOT/'benchmarks/tokenizers.py'))
PUD='104850482a6265c96739470ed1122abb83ae278d0da179ad5a026106f4444b82'
URL='https://huggingface.co/Qwen/Qwen4-35B-A3B/resolve/main/tiktoken.model'
# Additional storage symbols, never part of the ordinary Qwen token count.
PHRASES="""https://www.|http://www.|https://|http://|.org/|.net/|.com/|/index.html|/article/|/articles/|/news/|/docs/|/blog/|.html|.php?|.aspx|.json|.co.uk/|www.|.edu/|/search?|?page=|/category/| | | - | — | – | :: | / | • | of the| in the| to the| and the| for the| on the| with the| from the| by the| at the| is a| as a| to be| has been| in a| one of the| more than| that the| according to| part of| such as| as well as| it is| on a| for a| this is| which is| with a| about the| are the| by a| can be| on this| based on| of a| that is| around the| New York| United States| published on| last updated|Read more|Learn more|More information|All rights reserved|Terms of use|Privacy Policy|Sign in|Table of contents|Skip to content|Frequently asked questions|Source code|Open access|Full text|machine learning|artificial intelligence|search engine|open source| latest news| research paper| of Science| download the| version of| available at| published in| الجامعة| في هذه| في هذا| من خلال| في العراق| الولايات المتحدة| إلى أن| على أن| من أجل| المزيد من| اقرأ المزيد| آخر تحديث| في عام| في العالم| حقوق النشر| جميع الحقوق محفوظة| المزيد عن| الذكاء الاصطناعي| من الممكن| على الرغم من| وفقاً ل| البحث العلمي| الصفحة الرئيسية| تسجيل الدخول| لمزيد من المعلومات| شركة عالمية| من بين| من أهم| في مجال""".split('|')+[' | ']
def generate(data,groups):
    assert hashlib.sha256(data).hexdigest()==bench['QWEN_SHA']
    assert hashlib.sha256(json.dumps(groups,sort_keys=True).encode()).hexdigest()==PUD
    vocab=[base64.b64decode(row.split()[0]) for i,row in enumerate(data.splitlines()) if int(row.split()[1])==i]
    base=len(vocab)
    assert base==248044
    ids={s:i for i,s in enumerate(vocab)}
    for s in PHRASES:
        if s.encode() not in ids:
            ids[s.encode()]=len(vocab)
            vocab.append(s.encode())
    pat=regex.compile(bench['QWEN_PAT'])
    @lru_cache(65536)
    def bpe(b):
        if ids.get(b,base)<base:
            return [ids[b]]
        spans=[b[i:i+1] for i in range(len(b))]
        while len(spans)>1:
            priority,k=min((ids.get(a+c,base),i) for i,(a,c) in enumerate(zip(spans,spans[1:])))
            if priority>=base:
                break
            spans[k:k+2]=[spans[k]+spans[k+1]]
        return [ids[s] for s in spans]
    def tokens(text):
        return [t for w in pat.findall(text) for t in bpe(w.encode())]
    extensions=[tokens(w.decode()) for w in vocab[base:]]
    examples={lang:list(map(tokens,rows)) for lang,rows in groups.items()}
    general=sum([examples[k] for k in sorted(examples) if k!='ar'],[])+examples['en']*4
    tech=[tokens(f'https://www.example.org/news/article/{i}/data-{i%17}.html?page={i%39} {i%12+1:02d}/{i%28+1:02d}/2026 12:30:00 UTC') for i in range(500)]
    tech+=examples['en'][:500]
    out=bytearray(struct.pack('<II',base,len(vocab)))
    for word in vocab:
        out.append(len(word))
        out+=word
    for ids2 in extensions:
        out.append(len(ids2))
        out+=struct.pack(f'<{len(ids2)}I',*ids2)
    for train,boost in [(general,66),(examples['ar'],12),(tech,9)]:
        out+=bench['book'](train+[list(range(base,len(vocab)))]*boost,len(vocab))
    # Frozen classifications L|M, N, whitespace. CR and LF are handled separately.
    kind=regex.compile(r'(\p{L})|(\p{M})|(\p{N})|(\s)')
    out+=bytes(m.lastindex if (m:=kind.match(chr(i))) else 0 for i in range(0x110000))
    for s in ['the cat jumped across the fence.', 'بحث علمي عن المياه في العراق', '中文 123.45','we’ll go!\r\n  I\'ve changed.']:
        print(repr(s),tokens(s))
    return out

def main():
    ap=argparse.ArgumentParser()
    ap.add_argument('--vocab',type=Path)
    ap.add_argument('--training-json',type=Path)
    ap.add_argument('--check',action='store_true')
    args=ap.parse_args()
    raw=generate(args.vocab.read_bytes() if args.vocab else bench['download'](URL),
                 json.loads(args.training_json.read_bytes()) if args.training_json else bench['sentences']())
    print('dictionary',hashlib.sha256(raw).hexdigest(),len(raw))
    folder=ROOT/'token-data'
    if args.check:
        assert zlib.decompress(base64.b64decode(b''.join(p.read_bytes() for p in sorted(folder.glob('v1-*.b64')))))==raw
        return
    folder.mkdir(exist_ok=True)
    encoded=base64.b64encode(zlib.compress(raw,9))
    for i,start in enumerate(range(0,len(encoded),240000)):
        block=encoded[start:start+240000]
        (folder/f'v1-{i:02}.b64').write_bytes(b''.join(block[k:k+120]+b'\n' for k in range(0,len(block),120)))
    print('compressed base64 bytes',len(encoded))
if __name__=='__main__':
    main()
