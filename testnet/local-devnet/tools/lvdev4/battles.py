import json,re,sys
import os
L=os.environ.get("LV_OUT",".")
DEV=os.environ["LV_LOGS"]
S1,S2=45,4134; SETTLED=4400
names=['dbp','relay','relay2','cbp','carb']
chains={n:json.load(open(f"{L}/chains/{n if n!='dbp' else 'dbp'}.json")) for n in names}
bydh={n:{c[2]:c for c in chains[n]} for n in names}
allblk={}
for n in names:
    for c in chains[n]: allblk[c[2]]=c
dug={};cb={}
for ln in open(DEV+"/dugite-bp.log",errors='replace'):
    m=re.search(r'TraceForgedBlock slot=(\d+) block_no=(\d+) block_hash=([0-9a-f]+)',ln)
    if m: dug[int(m.group(1))]=(m.group(3),int(m.group(2)))
for ln in open(DEV+"/cardano-bp.log",errors='replace'):
    if '"TraceForgedBlock"' in ln:
        j=json.loads(ln)['data']; cb[j['slot']]=(j['block'],j['blockNo'])
# VRFs seen by haskell select views, keyed (slot,issuerHash)
vrf={}
for f in ("cardano-bp","cardano-arbiter"):
    for ln in open(f"{DEV}/{f}.log",errors='replace'):
        if 'PraosTiebreakerView' not in ln: continue
        j=json.loads(ln)['data']
        for k in ('newSuffixSelectView','oldSuffixSelectView'):
            v=j.get(k)
            if v and 'tieBreakVRF' in v: vrf[(v['slotNo'],v['issuerHash'])]=(v['tieBreakVRF'],v['blockNo'])
DI="c5c7569500c2110da26b279edbf957e995fe35859a525e467a3d177b"; CI="8d60c430db5e863ce149dc679eead1d5d95ace58ffe982cbc74583d2"
bat=[s for s in sorted(set(dug)&set(cb)) if S1<=s<=S2]
rows=[];stat=dict(win=0,lose=0,unk=0,rule_dis=0,node_dis=0,vrfunk=0)
for s in bat:
    dh,dn=dug[s]; ch,cn=cb[s]
    onchain={n:('D' if dh in bydh[n] else 'C' if ch in bydh[n] else '?') for n in names}
    # nodes only count if their chain reached past the slot with margin
    ok={n:(chains[n][-1][1]>s+20) for n in names}
    res=[onchain[n] for n in names if ok[n]]
    final=res[0] if res else '?'
    if len(set(res))>1: stat['node_dis']+=1
    if final=='D': stat['win']+=1
    elif final=='C': stat['lose']+=1
    else: stat['unk']+=1
    dv=allblk[dh][4] if dh in allblk else (vrf.get((s,DI),(None,))[0])
    cv=allblk[ch][4] if ch in allblk else (vrf.get((s,CI),(None,))[0])
    # rule
    if dn!=cn: exp='D' if dn>cn else 'C'; why='blockNo %d vs %d'%(dn,cn)
    elif dv and cv: exp='D' if dv<cv else 'C'; why='VRF lower (equal blockNo %d)'%dn
    else: exp='?'; why='VRF unavailable'; stat['vrfunk']+=1
    if exp!='?' and final!='?' and exp!=final: stat['rule_dis']+=1
    rows.append((s,dh,ch,dn,cn,dv,cv,exp,why,onchain,final))
print(len(bat),"battles",stat)
eq=[r for r in rows if r[3]==r[4]]; ne=[r for r in rows if r[3]!=r[4]]
print("equal blockNo battles",len(eq),"win D",sum(r[10]=='D' for r in eq),"lose",sum(r[10]=='C' for r in eq),"; unequal blockNo",len(ne),"win D",sum(r[10]=='D' for r in ne),"lose",sum(r[10]=='C' for r in ne))
print("rule says D for",sum(r[7]=='D' for r in rows),"C for",sum(r[7]=='C' for r in rows),"? for",sum(r[7]=='?' for r in rows))
print("disagree with rule:",[(r[0],r[7],r[10],r[8]) for r in rows if r[7]!='?' and r[10]!='?' and r[7]!=r[10]][:20])
print("node disagreement slots:",[(r[0],r[9]) for r in rows if len(set(v for n,v in r[9].items() if chains[n][-1][1]>r[0]+20))>1][:20])
import random; random.seed(1)
w=[r for r in rows if r[10]=='D']; l=[r for r in rows if r[10]=='C']
sample=w[:6]+l[:6] if w and l else rows[:12]
for r in sample:
    print(f"slot {r[0]} D={r[1][:12]} bn{r[3]} vrfD={(r[5] or 'n/a')[:16]} | C={r[2][:12]} bn{r[4]} vrfC={(r[6] or 'n/a')[:16]} | rule={r[7]} ({r[8]}) | adopted dbp/relay/relay2/cbp/arb={''.join(r[9][n] for n in names)}")
print("----- VRF distribution check")
nv=lambda x:int(x,16)/2**512
import statistics as st
dw=[nv(r[5]) for r in rows if r[10]=='D']; cw=[nv(r[6]) for r in rows if r[10]=='C' and r[6]]
cl=[nv(r[6]) for r in rows if r[10]=='D' and r[6]]; dl=[nv(r[5]) for r in rows if r[10]=='C' and r[5]]
f=lambda a:"n=%d mean=%.3f"%(len(a),st.mean(a)) if a else "n=0"
print("winner VRF (dugite wins)",f(dw),"| winner VRF (cbp wins)",f(cw),"| loser VRF (cbp lost)",f(cl),"| loser VRF (dugite lost, known)",f(dl))
print("cbp-win battles with cbp VRF known:",len(cw),"of",sum(r[10]=='C' for r in rows),"; dugite-win battles with cbp(loser) VRF known:",len(cl),"of",sum(r[10]=='D' for r in rows))
print("known-both battles:",sum(1 for r in rows if r[5] and r[6]),"consistent:",sum(1 for r in rows if r[5] and r[6] and r[7]==r[10]))
with open(L+"/battles-B.tsv","w") as o:
    o.write("slot\tdugite_hash\tcbp_hash\tdugite_blockNo\tcbp_blockNo\tdugite_vrf\tcbp_vrf\trule_winner\tfinal_winner\tadopted_dbp_relay_relay2_cbp_arb\n")
    for r in rows: o.write("\t".join(map(str,[r[0],r[1],r[2],r[3],r[4],r[5] or '',r[6] or '',r[7],r[10],''.join(r[9][n] for n in names)]))+"\n")
