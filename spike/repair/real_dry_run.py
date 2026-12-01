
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
m=ores(0x11650e6,XM); lv,e=ent(rd(m[2])); sl=[i for i,(k,v) in enumerate(e) if U('Q',v,0)[0]==BAD][0]; PK=e[sl][0]
print('parent slot key',ks_(PK),PK[8:60])
dl={};inos={};allr=Counter()
for k,v in walk(rt,DIR,DIR+4000):
    o,t=ks_(k); allr[t]+=1
    if t==9 and o==DIR: dl[k]=(U('Q',v,0)[0],U('Q',v,8)[0],U('H',v,16)[0],len(v))
    if t==3 and U('Q',v,0)[0]==DIR: inos[o]=v
    if t==3 and o==DIR: di=v
print('dir inode nchildren',U('i',di,56)[0],'| surviving drecs',len(dl),'| child inodes found',len(inos),'| leaves read',leaves,'skipped',skipped,dict(allr))
for k,(i,d,f,l) in dl.items(): print(' surviving',i,k[12:50],'date',d,'flags',f,'vlen',l,'hash ok',dkey(k[12:])==k)
surv={i for i,_,_,_ in dl.values()}
for o,v in inos.items(): print(' child inode',o,iname(v),'nlink',U('i',v,56)[0],'mode',oct(U('H',v,80)[0]),'create',U('Q',v,16)[0],'named by a surviving drec',o in surv)
miss=[(dkey(iname(v)),o) for o,v in inos.items() if o not in surv]
print('missing',len(miss),'| key equals parent slot key:',[k==PK for k,_ in miss])
