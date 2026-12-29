# Checks that the harness (os_boot_test.py) and the suite (init/src/bin/suite.rs) assign every required suite test to the same shard (a,b,c,d,f,g,h,i,j,l,m); exit 1 on a mismatch.
import re,sys
sys.path.insert(0,'scripts')
import os_boot_test as t
src=open('init/src/bin/suite.rs').read()
def arr(name):
    m=re.search(r'const '+name+r': \[&str; \d+\] = \[(.*?)\n    \];',src,re.S)
    return set(re.findall(r'"([^"]+)"',m.group(1)))
# in_b closure
m=re.search(r'let in_b = \|n: &str\| \{(.*?)\.contains\(&n\)',src,re.S)
inb=set(re.findall(r'"([^"]+)"',m.group(1)))
extra=re.search(r'\.contains\(&n\)\s*\|\|\s*n == "([^"]+)"',src[m.start():m.start()+20000])
if extra: inb.add(extra.group(1))
def rust_in_b(n): return n.startswith(("net_","netd_")) or n=="idle_netd_does_not_wake" or n in inb
C,D,F,G,Hh,I,J,Ll=arr('SHARD_C'),arr('SHARD_D'),arr('SHARD_F'),arr('SHARD_G'),arr('SHARD_H'),arr('SHARD_I'),arr('SHARD_J'),arr('SHARD_L')
Mm=arr('SHARD_M')
bad=0
# every test of the suite (not only the required ones), each in exactly one shard on both sides
for n in sorted(t.SUITE_TESTS):
    r=("l" if n in Ll else "b" if rust_in_b(n) else "c" if n in C else "d" if n in D else "f" if n in F else "g" if n in G else "h" if n in Hh else "i" if n in I else "j" if n in J else "m" if n in Mm else "a")
    p=("l" if t.is_shard_l_test(n) else "b" if t.is_shard_b_test(n) else "c" if t.is_shard_c_test(n) else "d" if t.is_shard_d_test(n) else "f" if t.is_shard_f_test(n) else "g" if t.is_shard_g_test(n) else "h" if t.is_shard_h_test(n) else "i" if t.is_shard_i_test(n) else "j" if t.is_shard_j_test(n) else "m" if t.is_shard_m_test(n) else "a")
    if r!=p: print("MISMATCH",n,"suite",r,"harness",p); bad+=1
# the lists name tests of the suite, and no list holds a test twice or shares one with another list
lists={"C":C,"D":D,"F":F,"G":G,"H":Hh,"I":I,"J":J,"L":Ll,"M":Mm}
for k,v in lists.items():
    for n in sorted(v-set(t.SUITE_TESTS)): print("NOT A TEST",k,n); bad+=1
# (shard l is a part of the network tests: each of its tests is one of them, and no other list holds a network test)
for n in sorted(Ll):
    if not (rust_in_b(n) and t.is_net_test(n)): print("NOT A NETWORK TEST",n); bad+=1
for k,v in lists.items():
    for n in sorted(v):
        if k!="L" and (rust_in_b(n) or t.is_net_test(n)): print("A NETWORK TEST IN LIST",k,n); bad+=1
names=[n for v in lists.values() for n in v]
for n in sorted({n for n in names if names.count(n)>1}): print("IN TWO LISTS",n); bad+=1
print("bad",bad,"checked",len(t.SUITE_TESTS))
sys.exit(1 if bad else 0)
