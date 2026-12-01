
import os,struct,sys,bisect,shutil,subprocess
U=lambda f,b,o: struct.unpack_from('<'+f,b,o); BS=4096
src,out=sys.argv[1],sys.argv[2]
f=open(src,'rb')
OFF=None
for o in range(0,1<<30,1<<20):
    f.seek(o); c=f.read((1<<20)+4096)
    for j in range(0,1<<20,4096):
        if c[j+32:j+36]==b'NXSB' : OFF=o+j; break
    if OFF is not None: break
print('container offset',OFF)
def rd(b,n=1): f.seek(OFF+b*BS); return f.read(BS*n)
def cks(b):
    a=c=0
    for (w,) in struct.iter_unpack('<I',b[8:]): a=(a+w)%0xffffffff; c=(c+a)%0xffffffff
    x=0xffffffff-((a+c)%0xffffffff); y=0xffffffff-((a+x)%0xffffffff); return (y<<32)|x
def node(b,var):
    fl,lv,nk=U('HHI',b,32); to,tl=U('HH',b,40); tab=56+to; ks=tab+tl; end=BS-40 if fl&1 else BS; out=[]
    for i in range(nk):
        if var: k,kl,v,vl=U('HHHH',b,tab+8*i); out.append((b[ks+k:ks+k+kl],b[end-v:end-v+vl] if v!=0xffff else b''))
        else:
            k,v=U('HH',b,tab+4*i); out.append((U('QQ',b,ks+k),U('IIQ',b,end-v) if lv==0 else U('Q',b,end-v)))
    return lv,out
sb=rd(0); xpd,=U('Q',sb,112); nd=U('I',sb,104)[0]&0x7fffffff; best=None
for i in range(nd):
    b=rd(xpd+i)
    if b[32:36]==b'NXSB' and cks(b)==U('Q',b,0)[0]:
        x=U('Q',b,16)[0]
        if not best or x>best[0]: best=(x,b)
nx=best[1]
def find(root,oid,xm):
    p=root
    while True:
        lv,e=node(rd(p),False); i=bisect.bisect_right([k for k,_ in e],(oid,xm))-1
        if i<0: return None
        if lv==0: return (e[i][0][1],e[i][1][2]) if e[i][0][0]==oid else None
        p=e[i][1][0]
cr=U('Q',rd(U('Q',nx,160)[0]),48)[0]; vp=find(cr,U('Q',nx,184)[0],(1<<64)-1)[1]; vs=rd(vp)
vr=U('Q',rd(U('Q',vs,128)[0]),48)[0]; smr=U('Q',vs,152)[0]; rt=U('Q',vs,136)[0]
sx=[];st=[smr]
while st:
    lv,e=node(rd(st.pop()),True)
    for k,v in e:
        if lv: st.append(U('Q',v,0)[0])
        elif U('Q',k,0)[0]>>60==1: sx.append(U('Q',k,0)[0]&((1<<60)-1))
sx.sort(); print('snapshots',sx,'live xid',U('Q',vs,16)[0])

DAM=sys.argv[3]; OID=int(sys.argv[4],16); OUTP=sys.argv[5]
REF=f
f=open(DAM,'rb')   # rd() now reads the damaged image
m=find(vr,OID,(1<<64)-1); orig_f=REF
def ks_(k): h,=U('Q',k,0); return h&((1<<60)-1),h>>60
leafnodes={}; par=None; stack=[rt]
while stack:
    oid=stack.pop(); mm=find(vr,oid,(1<<64)-1); b=rd(mm[1])
    if cks(b)!=U('Q',b,0)[0]: continue
    lv,e=node(b,True)
    if lv:
        for i,(k,v) in enumerate(e):
            if U('Q',v,0)[0]==OID: par=(oid,k,e[i+1][0] if i+1<len(e) else None)
            stack.append(U('Q',v,0)[0])
    else: leafnodes[oid]=(b,e)
print('parent slot key',ks_(par[1]),par[1][8:40])
DIR=ks_(par[1])[0]
dl={}; inos={}
for b,e in leafnodes.values():
    for k,v in e:
        o,t=ks_(k)
        if t==9 and o==DIR: dl[U('Q',v,0)[0]]=k
        if t==3: 
            p,=U('Q',v,0)
            if p==DIR: inos[o]=v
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
import unicodedata
def dkey(name):
    n=name.rstrip(b'\0').decode(); h=crc32c(unicodedata.normalize('NFD',n).encode('utf-32-le'))&0x3fffff
    return struct.pack('<QI',DIR|(9<<60),(h<<10)|(len(name)))+name
chk=sum(dkey(iname(inos[i]))==k for i,k in dl.items() if i in inos); print('hash check on surviving drecs:',chk,'of',sum(i in inos for i in dl))
if chk==0: 
    for i,k in list(dl.items())[:2]: print(k[:16].hex(), dkey(iname(inos[i]))[:16].hex() if i in inos else None)
miss=[i for i in inos if i not in dl]; print('inodes in dir',len(inos),'drecs left',len(dl),'missing',len(miss))
items=sorted((dkey(iname(inos[i])),i) for i in miss)
def order(k): return (U('Q',k,0)[0], U('I',k,8)[0]>>0 if False else 0, k[12:])
# order is by (objid,type) then name_len_and_hash then name
items.sort(key=lambda t:(U('I',t[0],8)[0], t[0][12:]))
lo=par[1]; hi=par[2]; inr=[(k,i) for k,i in items if k>=lo and True]
print('first rebuilt key equals parent key:', items and items[0][0]==lo, len(items))
od=orig_f; 

from collections import Counter
da=Counter()
for b,e in leafnodes.values():
    for k,v in e:
        if ks_(k)[1]==9 and ks_(k)[0]==DIR: da[U('Q',v,8)[0]]+=1
print('date_added in surviving siblings',da.most_common(3)); date=da.most_common(1)[0][0]
DT={0o120000:10,0o100000:8,0o040000:4}
def build(items,xid,oid):
    n=len(items); tl=max(64,((n+7)//8)*64); toc=b'';ks=b'';vs_=b''
    for k,i in items:
        v=struct.pack('<QQH',i,date,DT[U('H',inos[i],80)[0]&0o170000])
        toc+=struct.pack('<HHHH',len(ks),len(k),len(vs_)+len(v),len(v)); ks+=k; vs_=v+vs_
    body=bytearray(BS); struct.pack_into('<QQII',body,8,oid,xid,3,0xe); struct.pack_into('<HHI',body,32,2,0,n)
    free=BS-56-tl-len(ks)-len(vs_); struct.pack_into('<HHHHHHHH',body,40,0,tl,len(ks),free,0xffff,0,0xffff,0)
    body[56:56+len(toc)]=toc; body[56+tl:56+tl+len(ks)]=ks; body[BS-len(vs_):]=vs_
    struct.pack_into('<Q',body,0,cks(bytes(body))); return bytes(body)
new=build(items,m[0],OID); assert cks(new)==U('Q',new,0)[0]
f=orig_f; O=rd(m[1]); 
lv,a=node(O,True); lv,b_=node(new,True)
print('entries equal to original:',a==b_, '| bytes differing',sum(x!=y for x,y in zip(O,new)))
subprocess.run(['cp','-c',DAM,OUTP],check=True); g=open(OUTP,'r+b'); g.seek(OFF+m[1]*BS); g.write(new); g.close(); print('wrote 1 block at paddr',m[1],'xid',m[0])
