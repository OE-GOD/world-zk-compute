"""
Hash utilities for computing model_hash, input_hash, and result_hash.

These functions produce hashes compatible with the TEE enclave's hashing
behavior. Using these utilities ensures that on-chain verification will
match the enclave's attestation.

The functions use keccak256 (the Ethereum variant, as used by Solidity's
``keccak256()``). This requires either ``pysha3`` (via ``hashlib``),
``pycryptodome``, or ``web3`` to be installed.

Example usage::

    from worldzk.hash_utils import compute_model_hash, compute_input_hash

    # From a file path
    model_hash = compute_model_hash("path/to/model.json")

    # From raw bytes
    model_hash = compute_model_hash_from_bytes(b'{"learner":{}}')

    # Input hash from features
    input_hash = compute_input_hash([1.0, 2.5, 3.7])

    # Result hash from prediction scores
    result_hash = compute_result_hash([0.85])
"""

from __future__ import annotations

import logging
import math
from decimal import Decimal

logger = logging.getLogger(__name__)


def _keccak256(data: bytes) -> bytes:
    """Compute keccak256 hash of data.

    Tries multiple backends in order:
    1. pysha3 (via hashlib)
    2. pycryptodome (Crypto.Hash.keccak)
    3. web3.Web3.keccak
    """
    # Try hashlib (works if pysha3 is installed)
    try:
        import hashlib

        k = hashlib.new("keccak_256")
        k.update(data)
        return k.digest()
    except (ValueError, ImportError):
        logger.debug("pysha3 (hashlib) not available for keccak256", exc_info=True)

    # Try pycryptodome
    try:
        from Crypto.Hash import keccak  # type: ignore[import-untyped]

        k = keccak.new(digest_bits=256)
        k.update(data)
        return k.digest()
    except ImportError:
        logger.debug("pycryptodome not available for keccak256", exc_info=True)

    # Try web3
    try:
        from web3 import Web3

        return Web3.keccak(data)
    except ImportError:
        logger.debug("web3 not available for keccak256", exc_info=True)

    raise ImportError(
        "No keccak256 implementation found. "
        "Install pycryptodome or web3. "
        "Example: pip install pycryptodome (or: pip install worldzk[web3])"
    )


def compute_model_hash(path: str) -> str:
    """Compute model hash from a file path.

    Reads the raw file bytes and returns ``keccak256(file_bytes)``
    as a ``0x``-prefixed hex string.

    This matches the enclave's model hash computation.

    Args:
        path: Path to the model file (e.g. XGBoost JSON model).

    Returns:
        ``0x``-prefixed hex string of the 32-byte keccak256 hash.
    """
    with open(path, "rb") as f:
        data = f.read()
    return "0x" + _keccak256(data).hex()


def compute_model_hash_from_bytes(data: bytes) -> str:
    """Compute model hash from raw bytes.

    Returns ``keccak256(data)`` as a ``0x``-prefixed hex string.

    Args:
        data: Raw model file bytes.

    Returns:
        ``0x``-prefixed hex string of the 32-byte keccak256 hash.
    """
    return "0x" + _keccak256(data).hex()


def compute_input_hash(features: list[float]) -> str:
    """Compute input hash from a feature vector.

    This matches the enclave's computation:
    ``keccak256(serde_json::to_vec(&features))``, using
    :func:`_serialize_f64_list` for the JSON bytes.

    Args:
        features: List of float feature values.

    Returns:
        ``0x``-prefixed hex string of the 32-byte keccak256 hash.

    Raises:
        ValueError: If any feature is NaN or infinite.
    """
    json_bytes = _serialize_f64_list(features)
    return "0x" + _keccak256(json_bytes).hex()


def compute_result_hash(scores: list[float]) -> str:
    """Compute result hash from prediction scores.

    This matches the enclave's computation:
    ``keccak256(serde_json::to_vec(&scores))``, using
    :func:`_serialize_f64_list` for the JSON bytes.

    Args:
        scores: List of float prediction scores.

    Returns:
        ``0x``-prefixed hex string of the 32-byte keccak256 hash.

    Raises:
        ValueError: If any score is NaN or infinite.
    """
    json_bytes = _serialize_f64_list(scores)
    return "0x" + _keccak256(json_bytes).hex()


def compute_input_hash_from_json(json_bytes: bytes) -> str:
    """Compute input hash from raw JSON bytes.

    Use this when you already have the JSON-serialized feature array.

    Args:
        json_bytes: JSON-encoded feature array bytes.

    Returns:
        ``0x``-prefixed hex string of the 32-byte keccak256 hash.
    """
    return "0x" + _keccak256(json_bytes).hex()


def compute_result_hash_from_bytes(result_bytes: bytes) -> str:
    """Compute result hash from raw result bytes.

    Use this when you already have the raw result bytes (e.g. from
    hex-decoding the enclave's response ``result`` field).

    Args:
        result_bytes: Raw result bytes.

    Returns:
        ``0x``-prefixed hex string of the 32-byte keccak256 hash.
    """
    return "0x" + _keccak256(result_bytes).hex()


def _format_f64(value: float) -> str:
    """Format one finite f64 the way serde_json writes it.

    Same rule as ``formatF64`` in the TypeScript SDK (``sdk/typescript/src/hash.ts``):
    both use the shortest digit string that reads back as the same number, then
    - leading-digit exponent from -5 to 15: plain decimal, with ``.0`` added to
      whole numbers (``1.0``, ``0.00001``, ``1000000000000000.0``);
    - any other exponent: scientific with an explicit sign (``1e+16``, ``2.5e-6``);
    - negative zero keeps its sign (``-0.0``).

    Raises:
        ValueError: If the value is NaN or infinite. serde_json would write
            ``null``, which no f64 reads back as; the Rust and TypeScript SDKs
            refuse these values too.
    """
    try:
        v = float(value)
    except OverflowError:
        raise ValueError(f"f64 values must be finite (no NaN or Infinity), got {value!r}") from None
    if not math.isfinite(v):
        raise ValueError(f"f64 values must be finite (no NaN or Infinity), got {v!r}")
    sign = "-" if math.copysign(1.0, v) < 0 else ""
    a = abs(v)
    if a == 0:
        return sign + "0.0"
    # repr() gives the shortest round-trip digits; Decimal splits them out.
    _, digit_tuple, dec_exp = Decimal(repr(a)).as_tuple()
    raw = "".join(map(str, digit_tuple))
    exp = len(raw) + dec_exp - 1
    digits = raw.rstrip("0")
    if -5 <= exp <= 15:
        if len(digits) - 1 <= exp:
            return sign + digits + "0" * (exp + 1 - len(digits)) + ".0"
        if exp >= 0:
            return sign + digits[: exp + 1] + "." + digits[exp + 1 :]
        return sign + "0." + "0" * (-exp - 1) + digits
    fraction = "." + digits[1:] if len(digits) > 1 else ""
    return sign + digits[0] + fraction + "e" + ("-" if exp < 0 else "+") + str(abs(exp))


def _serialize_f64_list(values: list[float]) -> bytes:
    """Serialize a list of floats to the JSON bytes Rust's serde_json produces.

    Matches ``serde_json::to_vec(&Vec<f64>)``: no spaces, and each number laid
    out as serde_json lays it out (see :func:`_format_f64`). Values are
    converted with ``float()``, so ``1`` is written as ``1.0``.

    Returns:
        JSON bytes (e.g. ``b'[1.0,2.5,3.7]'``).

    Raises:
        ValueError: If any value is NaN or infinite.
    """
    return ("[" + ",".join(_format_f64(v) for v in values) + "]").encode("utf-8")
