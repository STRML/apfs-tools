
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
leaves=[]; stack=[rt]
while stack:
    oid=stack.pop(); m=find(vr,oid,(1<<64)-1); b=rd(m[1]); lv,e=node(b,True)
    if lv: stack+=[U('Q',v,0)[0] for _,v in e]
    else:
        ty=[U('Q',k,0)[0]>>60 for k,_ in e]; ob={U('Q',k,0)[0]&((1<<60)-1) for k,_ in e}
        shared=m[0]<=sx[-1]
        leaves.append((oid,m,len(e),set(ty),len(ob),shared))
dr=[l for l in leaves if l[5] and l[3]=={9} and l[4]==1]; print('leaves',len(leaves),'shared drec-only single-dir',len(dr))
dr.sort(key=lambda l:(-l[1][0],l[2])); pick=[('drecleaf',dr[0] if dr else None)]
mx=[l for l in leaves if l[5] and 9 in l[3] and 3 in l[3]]; mx.sort(key=lambda l:-l[2]); pick.append(('mixedleaf',mx[0] if mx else None))
for name,l in pick:
    if not l: print('none for',name); continue
    print(name,'oid',hex(l[0]),'map xid,paddr',l[1],'nkeys',l[2],'types',l[3],'affected snapshots',[x for x in sx if x>=l[1][0]])
    dst=out+'/'+name+'.raw'; subprocess.run(['cp','-c',src,dst],check=True)
    g=open(dst,'r+b'); g.seek(OFF+l[1][1]*BS); g.write(os.urandom(BS)); g.close()
subprocess.run(['cp','-c',src,out+'/control.raw'],check=True)
