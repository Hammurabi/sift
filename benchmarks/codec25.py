"""Lossless compression pilot on all v6 body frames of the frozen fixture.

Produces aggregate counts only. Candidate codecs do not modify the real store.
Use python3 -I benchmarks/codec25.py ./sift pilot.json on Linux with zstd.
"""
import argparse
import bz2
from collections import Counter
import ctypes
from ctypes.util import find_library
from hashlib import sha256
import io
import json
import lzma
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
from tempfile import TemporaryDirectory
from time import perf_counter

sys.path.insert(0,str(Path(__file__).resolve().parent))
import replay25 as r
from evaluate19 import require


def number(stream):
    value = 0
    for j in range(5):
        b = stream.read(1)[0]
        value |= (b & 127) << (7*j)
        if b < 128:
            return value
    raise ValueError("invalid frame length")


def zstd(packed, *args):
    return subprocess.run(["zstd","-q","-c","-T1",*args],input=packed,stdout=subprocess.PIPE,
                          timeout=240,check=True).stdout


def frames(store):
    for path in sorted(store.rglob("atlas.sft")):
        s = io.BytesIO(path.read_bytes())
        require(s.read(8)==b"SIFT-X6\0","wrong format")
        n,_,_,size=struct.unpack("<4I",s.read(16))
        metadata=number(s)
        s.seek(number(s),1)
        raw, length = number(s), number(s)
        body = zstd(s.read(length),"-d")
        require(raw==len(body) and raw+metadata==size and len(s.read())==32, "incorrect extent")
        yield n, body, length


# UTF-8 only uses 80..BF as continuation bytes and never uses F5..FF.
# At a scalar boundary these 75 byte values can represent a dictionary
# reference. The first 35 references take one byte, the next 10240 take two.
WORD = re.compile(rb" ?(?:[A-Za-z]{3,}|[0-9]{3,}|[\x80-\xff]{3,})")
CODE = re.compile(rb"[\xc2-\xdf].|[\xe0-\xef]..|[\xf0-\xf4]...|[\x98-\xbf].|[\x80-\x97\xf5-\xff]",re.S)


def tokenize(data):
    data.decode("utf-8")
    freq = Counter(WORD.findall(data))
    order = sorted((w for w, n in freq.items() if n>2),
                   key=lambda w: (-(len(w)-2)*(freq[w]-1),w))[:10275]
    def code(i):
        if i<35:
            return bytes([128+i if i<24 else 245+i-24])
        return bytes([152+(i-35)//256,(i-35)%256])
    mapping = {w:code(i) for i,w in enumerate(order)}
    return struct.pack("<H",len(order))+b"".join(w+b"\0" for w in order)+WORD.sub(
        lambda m:mapping.get(m[0],m[0]),data)


def restore(data):
    count = int.from_bytes(data[:2],"little")
    items = data[2:].split(b"\0",count)
    stream = items.pop()
    def word(m):
        code = m[0]
        first = code[0]
        if 194<=first<=244:
            return code
        if len(code)==1:
            return items[first-128 if first<152 else first-245+24]
        return items[35+256*(first-152)+code[1]]
    return CODE.sub(word,stream)


def codecs(tmp):
    yield "zstd16",lambda b:zstd(b,"-16"),lambda b:zstd(b,"-d")
    yield "zstd19",lambda b:zstd(b,"-19"),lambda b:zstd(b,"-d")
    yield "dictionary_zstd19",lambda b:zstd(tokenize(b),"-19"),lambda b:restore(zstd(b,"-d"))
    yield "bzip2",bz2.compress,bz2.decompress
    yield "lzma6",lambda b:lzma.compress(b,preset=6),lzma.decompress
    yield "dictionary_lzma6",lambda b:lzma.compress(tokenize(b),preset=6),lambda b:restore(lzma.decompress(b))
    if find_library("brotlienc") and find_library("brotlidec"):
        enc = ctypes.CDLL(find_library("brotlienc")).BrotliEncoderCompress
        dec = ctypes.CDLL(find_library("brotlidec")).BrotliDecoderDecompress
        size = ctypes.c_size_t
        io_args = [size,ctypes.c_char_p,ctypes.POINTER(size),ctypes.c_void_p]
        enc.argtypes=[ctypes.c_int]*3+io_args
        dec.argtypes=io_args
        def convert(f,b,*args):
            buf = ctypes.create_string_buffer((96<<20)+(1<<20))
            n = size(len(buf))
            require(f(*args,len(b),b,ctypes.byref(n),buf)==1,"Brotli failed")
            return buf[:n.value]
        yield "brotli11",lambda b:convert(enc,b,11,24,1),lambda b:convert(dec,b)
    executable = shutil.which("7zz") or shutil.which("7z")
    if executable:
        archive = tmp/"frame.7z"
        def encode(data):
            archive.unlink(missing_ok=True)
            subprocess.run([executable,"a","-si","-t7z","-m0=PPMd:o=8:mem=128m","-bd","-y",archive],
                           input=data,stdout=subprocess.DEVNULL,check=True,timeout=240)
            return archive.read_bytes()
        def decode(data):
            archive.write_bytes(data)
            return subprocess.check_output([executable,"x","-so",archive],timeout=240)
        yield "ppmd8",encode,decode


def study(tmp,store,count):
    blocks = list(frames(store))
    require(sum(n for n,_,_ in blocks)==count,"incomplete snapshot")
    original = r.g.directory(store)["directory_bytes"]
    payload = sum(length for _,_,length in blocks)
    result = dict(documents=count,directory_bytes=original,frames=len(blocks),body_bytes=payload,
                  raw_body_bytes=sum(len(b) for _,b,_ in blocks),other_bytes=original-payload,codecs={})
    for key,compress,expand in codecs(tmp):
        total,encode,decode = 0,0.,0.
        for _,body,_ in blocks:
            start=perf_counter()
            encoded=compress(body)
            mid=perf_counter()
            decoded=expand(encoded)
            stop=perf_counter()
            require(decoded==body,"non-reversible codec")
            total+=len(encoded)
            encode+=mid-start
            decode+=stop-mid
        result["codecs"][key] = dict(round_trip=True,body_bytes=total,encode_s=encode,decode_s=decode,
                                       estimated_bytes_per_page=(original-payload+total)/count)
        print(key,round((original-payload+total)/count,2),round(encode,2),round(decode,2),flush=True)
    return result


def run(tmp,binary):
    path=tmp/"original.wet"
    store=tmp/"fixture"
    expected=r.previous("frozen")["web"]
    with path.open("w+b") as f:
        digest=r.wet.download(r.OBJECT,f)
    require(digest=="520c6cf370b893275b366b75c7ae6a924617b5d898368f480160418cae8a7ecc","unexpected input")
    report,_=r.timed(binary,store,*r.WRITE,"--ram-bootstrap","--staged","import",path,*r.wet.WET)
    require(all(report[k]==v for k,v in r.live17.EXPECTED.items()),"counts changed")
    path.unlink()
    r.g.call(binary,store,"pack")
    check=r.g.call(binary,store,"check")
    require(check["draft_identity"]==r.EXPANDED==expected["expanded_sha256"]
            and check["draft_documents"]==20955 and check["integrity"]=="ok","fixture changed")
    return dict(original_sha256=digest,expanded_sha256=r.EXPANDED,binary_sha256=sha256(binary.read_bytes()).hexdigest(),
                **study(tmp,store,20955))


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary",type=Path)
    parser.add_argument("output",type=Path)
    args=parser.parse_args()
    with TemporaryDirectory() as temp:
        args.output.write_text(json.dumps(run(Path(temp),args.binary.resolve()),indent=2)+"\n")
