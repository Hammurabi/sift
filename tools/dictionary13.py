"""Price independent DEFLATE groups and a shared prefix on UTF-8 JSONL bodies.

Pass --documents pages.jsonl. Reports total serialized bytes, cold read
amplification, and serialized bytes to rewrite a touched group after deleting
each document once. This measures a group-local replacement, excluding WAL,
free pages, global directories and compaction. No codebooks are pre-installed.
"""
import argparse
import json
from pathlib import Path
import struct
import zlib

U32 = struct.Struct("<I")
HEADER = struct.Struct("<4sIIII")
def pack(values):
    return struct.pack(f"<{len(values)}I", *values)


def compress(raw, prefix=b""):
    obj=zlib.compressobj(6, wbits=-15, zdict=prefix)
    return obj.compress(raw)+obj.flush()


def inflate(data, prefix=b""):
    obj=zlib.decompressobj(wbits=-15, zdict=prefix)
    result=obj.decompress(data)+obj.flush()
    if not obj.eof or obj.unused_data:
        raise ValueError("invalid subblock")
    return result


def group(docs, width, shared):
    head=0
    size=0
    if shared:
        # Keep at least one subblock behind the dictionary when possible.
        while head<len(docs)-width and size<4096:
            size+=len(docs[head])
            head+=1
    prefix=b"".join(docs[:head])
    frames, offsets=bytearray(compress(prefix) if head else b""), []
    for pos in range(head,len(docs),width):
        offsets.append(len(frames))
        frames.extend(compress(b"".join(docs[pos:pos+width]),prefix))
    block=pack([len(docs),head,*map(len,docs),*offsets])+frames
    return U32.pack(zlib.crc32(block))+block


def check(blob, docs, width):
    body=memoryview(blob)[4:]
    if zlib.crc32(body)!=U32.unpack_from(blob)[0]:
        raise ValueError("damaged group")
    n,head=struct.unpack_from("<II",body)
    lens=struct.unpack_from(f"<{n}I",body,8)
    m=(n-head+width-1)//width
    offsets=struct.unpack_from(f"<{m}I",body,8+4*n)
    frames=body[8+4*(n+m):]
    offsets=(*offsets,len(frames))
    prefix=inflate(frames[:offsets[0]]) if head else b""
    if n!=len(docs) or prefix!=b"".join(docs[:head]) or tuple(map(len,docs))!=lens:
        raise ValueError("bad group mapping")
    inflated=n*len(prefix)
    for i in range(m):
        p=head+i*width
        raw=inflate(frames[offsets[i]:offsets[i+1]],prefix)
        part=docs[p:p+width]
        if raw!=b"".join(part):
            raise ValueError("subblock failed to round trip")
        inflated+=len(part)*len(raw)
    return inflated


def trial(rows,limit,width,shared):
    groups=[]
    buf=[]
    size=0
    for doc in rows:
        if buf and (size+len(doc)>limit or len(buf)>=128):
            groups.append(buf)
            size,buf=0,[]
        buf.append(doc)
        size+=len(doc)
    groups.append(buf)
    encoded=bytearray()
    directory=[]
    first=inflated=rewrites=0
    for docs in groups:
        directory.extend([first,len(encoded)])
        first+=len(docs)
        data=group(docs,width,shared)
        encoded+=data
        inflated+=check(data,docs,width)
        for i in range(len(docs)):
            kept=docs[:i]+docs[i+1:]
            if kept:
                changed=group(kept,width,shared)
                check(changed,kept,width)
                rewrites+=len(changed)
    header=HEADER.pack(b"SD13",limit,width,int(shared),len(groups))
    length=len(header)+len(pack(directory))+len(encoded)
    return dict(group_kib=limit//1024,part_docs=width,shared=shared,groups=len(groups),bytes=length,
                bytes_per_document=round(length/first,3),verified=first,
                cold_inflate_ratio=round(inflated/max(1,sum(map(len,rows))),4),
                mean_delete_rewrite_bytes=round(rewrites/first,3))


def run(path):
    if path.stat().st_size>64<<20:
        raise ValueError("sample at most 64 MiB")
    with path.open(encoding="utf-8-sig") as file:
        rows=[json.loads(line)["text"].encode() for line in file if line.strip()]
    if not rows or len(rows)>10000 or any(len(r)>65536 for r in rows):
        raise ValueError("sample 1..10000 documents of up to 64 KiB each")
    return [trial(rows,limit*1024,width,d) for limit in (16,32,48,64)
            for width in (1,2,4,8) for d in (False,True)]


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--documents",type=Path,required=True)
    print(json.dumps(run(parser.parse_args().documents),indent=2))
