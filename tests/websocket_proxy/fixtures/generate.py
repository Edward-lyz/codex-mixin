"""Rebuild the offline TLS fixtures with Python's cryptography package.

The fixed, public Ed25519 seeds are exclusively for these loopback tests.
Run with 'uv run --with cryptography generate.py' to reproduce the DER files.
"""

from datetime import datetime, timezone
from pathlib import Path

from cryptography import x509
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.x509.oid import ExtendedKeyUsageOID, NameOID

out = Path(__file__).parent
der = serialization.Encoding.DER
ca_key = Ed25519PrivateKey.from_private_bytes(bytes([1]) * 32)
server_key = Ed25519PrivateKey.from_private_bytes(bytes([2]) * 32)
issuer = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Codex Mixin loopback test CA")])
builder = (
    x509.CertificateBuilder()
    .issuer_name(issuer)
    .not_valid_before(datetime(2020, 1, 1, tzinfo=timezone.utc))
    .not_valid_after(datetime(2100, 1, 1, tzinfo=timezone.utc))
)
ca = (
    builder.subject_name(issuer).serial_number(1).public_key(ca_key.public_key())
    .add_extension(x509.BasicConstraints(ca=True, path_length=0), critical=True)
    .sign(ca_key, None)
)
(out / "ca.der").write_bytes(ca.public_bytes(der))
for serial, filename, host in [(2, "proxy.der", "localhost"), (3, "origin.der", "origin.test")]:
    cert = (
        builder.subject_name(x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, host)]))
        .serial_number(serial).public_key(server_key.public_key())
        .add_extension(x509.SubjectAlternativeName([x509.DNSName(host)]), critical=False)
        .add_extension(x509.ExtendedKeyUsage([ExtendedKeyUsageOID.SERVER_AUTH]), critical=False)
        .sign(ca_key, None)
    )
    (out / filename).write_bytes(cert.public_bytes(der))
(out / "server-key.der").write_bytes(
    server_key.private_bytes(der, serialization.PrivateFormat.PKCS8, serialization.NoEncryption())
)
