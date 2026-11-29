"""eth_call verifyDAGProofStylus(bytes,bytes32,bytes,bytes) with the phase1a DAG fixture.

The proof hex is about 268 KB, and Linux refuses a command-line argument longer than
128 KB, so `cast call` cannot take it. This script reads the fixture and encodes the
call itself. Prints true or false; exits 1 on an RPC error or an empty result.

Environment: FIXTURE (fixture path), SELECTOR (0x + 4-byte selector),
REMAINDER_VERIFIER (contract address), RPC_URL; PRINT_ONLY=1 prints the calldata.
"""
import json
import os
import sys
import urllib.request

fixture = json.load(open(os.environ["FIXTURE"]))
selector = bytes.fromhex(os.environ["SELECTOR"][2:])

def word(n):
    return n.to_bytes(32, "big")

def dyn(hexstr):
    b = bytes.fromhex(hexstr[2:])
    return word(len(b)) + b + b"\0" * (-len(b) % 32)

proof, pub, gens = (dyn(fixture[k]) for k in ("proof_hex", "public_inputs_hex", "gens_hex"))
head = word(128) + bytes.fromhex(fixture["circuit_hash_raw"][2:]) + word(128 + len(proof)) + word(128 + len(proof) + len(pub))
data = "0x" + (selector + head + proof + pub + gens).hex()
if os.environ.get("PRINT_ONLY"):
    print(data)
    sys.exit(0)
req = {"jsonrpc": "2.0", "id": 1, "method": "eth_call",
       "params": [{"to": os.environ["REMAINDER_VERIFIER"], "data": data}, "latest"]}
r = urllib.request.Request(os.environ["RPC_URL"], json.dumps(req).encode(), {"Content-Type": "application/json"})
resp = json.load(urllib.request.urlopen(r, timeout=300))
if "error" in resp:
    print(resp["error"])
    sys.exit(1)
result = resp.get("result", "0x")
if result in ("0x", ""):
    print("empty result (no contract, or the call returned nothing)")
    sys.exit(1)
print("true" if int(result, 16) == 1 else "false")
