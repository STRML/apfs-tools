
import os,struct,sys
D=sys.argv[1]; fd=os.open(D,os.O_RDONLY); BS=4096
def rd(b,n=1): return os.pread(fd,BS*n,b*BS)
U=lambda f,b,o: struct.unpack_from('<'+f,b,o)
def cks(b):
    a=c=0
    for (w,) in struct.iter_unpack('<I',b[8:]):
        a=(a+w)%0xffffffff; c=(c+a)%0xffffffff
    x=0xffffffff-((a+c)%0xffffffff); y=0xffffffff-((a+x)%0xffffffff)
    return (y<<32)|x
def hdr(b):
    o,oid,xid,t,st=U('QQQII',b,0); return dict(stored=hex(o),calc=hex(cks(b)),oid=hex(oid),xid=xid,type=hex(t),sub=hex(st))
def node(b):
    fl,lv,nk=U('HHI',b,32); to,tl=U('HH',b,40); tab=56+to; ks=tab+tl; end=BS-40 if fl&1 else BS
    out=[]
    for i in range(nk):
        k,v=U('HH',b,tab+4*i); key=U('QQ',b,ks+k); p=end-v
        out.append((key,U('IIQ',b,p) if lv==0 else U('Q',b,p)))
    return lv,out
def find(root,oid):
    res=[];stack=[root];cnt=0
    while stack:
        p=stack.pop();b=rd(p);cnt+=1
        lv,e=node(b)
        if lv==0: res+=[(k,v) for k,v in e if k[0]==oid]
        else:
            for i,(k,v) in enumerate(e):
                nxt=e[i+1][0] if i+1<len(e) else (1<<64,0)
                if k[0]<=oid and nxt[0]>=oid: stack.append(v[0])
    return res,cnt
sb=rd(0); xpd,=U('Q',sb,112); ndesc,=U('I',sb,104)
best=None
for i in range(ndesc&0x7fffffff):
    b=rd(xpd+i)
    if b[32:36]==b'NXSB' and cks(b)==U('Q',b,0)[0]:
        x=U('Q',b,16)[0]
        if not best or x>best[0]: best=(x,b)
x,nx=best; om,=U('Q',nx,160); fs,=U('Q',nx,184)
r,_=find(U('Q',rd(om),48)[0],fs); vp=max(r)[1][2]; vs=rd(vp)
print('nx xid',x,'apsb paddr',vp,hdr(vs))

import bisect,functools,time
from concurrent.futures import ThreadPoolExecutor
T0=time.time()
vom,=U('Q',vs,128); oroot=U('Q',rd(vom),48)[0]
ocache={}
def onode(p):
    if p not in ocache: ocache[p]=node(rd(p))
    return ocache[p]
def ores(oid,xmax):
    p=oroot
    while True:
        lv,e=onode(p); i=bisect.bisect_right([k for k,_ in e],(oid,xmax))-1
        if i<0: return None
        if lv==0: return e[i][1] if e[i][0][0]==oid else None
        p=e[i][1][0]
BAD=0x1165657
def fskeys(b):
    fl,lv,nk=U('HHI',b,32); to,tl=U('HH',b,40); tab=56+to; ks=tab+tl; end=BS-40 if fl&1 else BS
    out=[]
    for i in range(nk):
        k,kl,v,vl=U('HHHH',b,tab+8*i); key=b[ks+k:ks+k+kl]; out.append((key,U('Q',b,end-v)[0]&0xffffffffffffff))
    return lv,out
def kd(key):
    h,=U('Q',key,0); return 'objid',h&((1<<60)-1),'type',h>>60,'rest',key[8:60]
rt,=U('Q',vs,136); print('root',hex(rt),'snapshots',U('Q',vs,216))
XM=(1<<64)-1

import unicodedata
from collections import Counter
DIR=55593475
def ks_(k): h,=U('Q',k,0); return h&((1<<60)-1),h>>60
def ent(b):
    fl,lv,nk=U('HHI',b,32); to,tl=U('HH',b,40); tab=56+to; ks=tab+tl; end=BS-40 if fl&1 else BS; out=[]
    for i in range(nk):
        k,kl,v,vl=U('HHHH',b,tab+8*i); out.append((b[ks+k:ks+k+kl], b[end-v:end-v+vl] if lv==0 else b[end-v:end-v+8]))
    return lv,out
skipped=[];leaves=0
def walk(oid,lo,hi):
    global leaves
    m=ores(oid,XM); b=rd(m[2])
    if cks(b)!=U('Q',b,0)[0]: skipped.append((hex(oid),m)); return
    lv,e=ent(b)
    if lv==0:
        leaves+=1
        for k,v in e:
            if lo<=ks_(k)[0]<=hi: yield k,v
        return
    for i,(k,v) in enumerate(e):
        a=ks_(k)[0]; n=ks_(e[i+1][0])[0] if i+1<len(e) else 1<<60
        if a<=hi and n>=lo: yield from walk(U('Q',v,0)[0],lo,hi)
def iname(v):
    n,=U('H',v,92); p=96+4*n
    for j in range(n):
        ty,fl,sz=U('BBH',v,96+4*j)
        if ty==4: return v[p:p+sz]
        p+=(sz+7)&~7
def crc32c(d):
    c=0xffffffff
    for x in d:
        c^=x
        for _ in range(8): c=(c>>1)^(0x82f63b78 if c&1 else 0)
    return c
def dkey(name):
    n=name.rstrip(b'\0').decode(); h=crc32c(unicodedata.normalize('NFD',n).encode('utf-32-le'))&0x3fffff
    return struct.pack('<QI',DIR|(9<<60),(h<<10)|len(name))+name

import time
def walkx(oid,lo,hi,xm):
    m=ores(oid,xm); b=rd(m[2])
    if cks(b)!=U('Q',b,0)[0]: skipped.append((hex(oid),m)); return
    lv,e=ent(b)
    if lv==0:
        for k,v in e:
            if lo<=ks_(k)[0]<=hi: yield k,v
        return
    for i,(k,v) in enumerate(e):
        a=ks_(k)[0]; n=ks_(e[i+1][0])[0] if i+1<len(e) else 1<<60
        if a<=hi and n>=lo: yield from walkx(U('Q',v,0)[0],lo,hi,xm)
def ino(o,xm):
    for k,v in walkx(rt,o,o,xm):
        if ks_(k)==(o,3): return v
def show(l,o,xm):
    v=ino(o,xm)
    print(l,o,'parent',U('Q',v,0)[0] if v else None,'private_id',U('Q',v,8)[0] if v else None,'name',iname(v) if v else None,'mode',oct(U('H',v,80)[0]) if v else None, 'create',time.strftime('%F %T',time.localtime(U('Q',v,16)[0]/1e9)) if v else None,'nlink',U('i',v,56)[0] if v else None); return v

m=ores(0x11650e6,XM); lv,e=ent(rd(m[2])); sl=[i for i,(k,v) in enumerate(e) if U('Q',v,0)[0]==BAD][0]; PK=e[sl][0]
T=48262764
for x,l in ((XM,'live'),(3465157,'snap65'),(3463574,'snap64'),(3463153,'snap63'),(3461925,'snap62'),(3457227,'snap61')):
    v=ino(T,x); print(l,'inode',T,'parent',U('Q',v,0)[0] if v else None,'name',iname(v) if v else None)
v=ino(T,XM)
nm=iname(v); k=dkey(nm); print('key equals parent slot key',k==PK,'mode',oct(U('H',v,80)[0]),'nlink',U('i',v,56)[0],'ctime',time.strftime('%F %T',time.localtime(U('Q',v,32)[0]/1e9)))
val=struct.pack('<QQH',T,1795702326014658699,8)
body=bytearray(BS); struct.pack_into('<QQII',body,8,BAD,3459126,3,0xe); struct.pack_into('<HHI',body,32,2,0,1)
tl=64; free=BS-56-tl-len(k)-len(val); struct.pack_into('<HHHHHHHH',body,40,0,tl,len(k),free,0xffff,0,0xffff,0)
body[56:64]=struct.pack('<HHHH',0,len(k),len(val),len(val)); body[56+tl:56+tl+len(k)]=k; body[BS-len(val):]=val
struct.pack_into('<Q',body,0,cks(bytes(body))); n=bytes(body); assert cks(n)==U('Q',n,0)[0]
lv,ee=ent(n); print('rebuilt node decodes',lv,len(ee),ee[0][0]==PK); open('/private/tmp/claude-501/-Users-samuelreed-git-oss-apfs-snapshot-prune/09451f09-d133-4a4c-9148-5768171a9042/scratchpad/rebuilt-real.bin','wb').write(n)
rb=rd(0); print('would replace block',498927471,'oid',hex(BAD),'xid',3459126,'on disk now stored cksum',hex(U('Q',rd(498927471),0)[0]))
