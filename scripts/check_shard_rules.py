# Checks that the harness (os_boot_test.py) and the suite (init/src/bin/suite.rs) assign every required suite test to the same shard (a,b,c,d,f); exit 1 on a mismatch.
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
C,D,F=arr('SHARD_C'),arr('SHARD_D'),arr('SHARD_F')
bad=0
for n in sorted(set(t.REQUIRED)&set(t.SUITE_TESTS)):
    r=("b" if rust_in_b(n) else "c" if n in C else "d" if n in D else "f" if n in F else "a")
    p=("b" if t.is_shard_b_test(n) else "c" if t.is_shard_c_test(n) else "d" if t.is_shard_d_test(n) else "f" if t.is_shard_f_test(n) else "a")
    if r!=p: print("MISMATCH",n,"suite",r,"harness",p); bad+=1
print("bad",bad,"checked",len(set(t.REQUIRED)&set(t.SUITE_TESTS)))
sys.exit(1 if bad else 0)
