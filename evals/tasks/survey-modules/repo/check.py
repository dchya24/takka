import json, sys
EXPECTED = {"auth": {"owner": "ana", "timeout_ms": 1750, "retries": 2}, "billing": {"owner": "budi", "timeout_ms": 2000, "retries": 1}, "catalog": {"owner": "citra", "timeout_ms": 750, "retries": 5}, "delivery": {"owner": "dewi", "timeout_ms": 750, "retries": 3}, "email": {"owner": "eko", "timeout_ms": 500, "retries": 5}, "files": {"owner": "fitri", "timeout_ms": 1250, "retries": 1}, "geo": {"owner": "gita", "timeout_ms": 750, "retries": 4}, "health": {"owner": "hadi", "timeout_ms": 2000, "retries": 1}, "inventory": {"owner": "indra", "timeout_ms": 1250, "retries": 1}, "jobs": {"owner": "joko", "timeout_ms": 2000, "retries": 1}, "kyc": {"owner": "kiki", "timeout_ms": 750, "retries": 2}, "ledger": {"owner": "lina", "timeout_ms": 500, "retries": 5}}
got = json.load(open("report.json"))
bad = [k for k in EXPECTED if got.get(k) != EXPECTED[k]]
extra = [k for k in got if k not in EXPECTED]
if bad or extra:
    print("mismatch:", bad, "extra:", extra); sys.exit(1)
print("ok")
