"""Makes aes_gcm_256.json, the AES-GCM test vectors src/backend.rs checks,
from Wycheproof's: the ones with a 256-bit key, 96-bit nonce, 128-bit tag and
no additional data, as e2ep uses AES-GCM.

    curl -LO https://raw.githubusercontent.com/C2SP/wycheproof/main/testvectors_v1/aes_gcm_test.json
    python3 aes_gcm_256.py aes_gcm_test.json > aes_gcm_256.json
"""

import json
import sys

source = json.load(open(sys.argv[1]))
tests = [
    {k: t[k] for k in ("tcId", "comment", "key", "iv", "msg", "ct", "tag", "result")}
    for g in source["testGroups"]
    if (g["keySize"], g["ivSize"], g["tagSize"]) == (256, 96, 128)
    for t in g["tests"]
    if t["aad"] == ""
]
json.dump(
    {
        "source": "https://github.com/C2SP/wycheproof, testvectors_v1/aes_gcm_test.json",
        "license": "Apache-2.0",
        "tests": tests,
    },
    sys.stdout,
    indent=1,
)
print()
