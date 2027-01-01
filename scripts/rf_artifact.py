"""Encrypt and sign a RustForge release artifact, or verify and decrypt it."""

import argparse
import os
import tempfile
from pathlib import Path

from cryptography.exceptions import InvalidSignature, InvalidTag, UnsupportedAlgorithm
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives import serialization as pem
from cryptography.hazmat.primitives.asymmetric.mldsa import (
    MLDSA87PrivateKey,
    MLDSA87PublicKey,
)
from cryptography.hazmat.primitives.asymmetric.mlkem import (
    MLKEM1024PrivateKey,
    MLKEM1024PublicKey,
)
from cryptography.hazmat.primitives.ciphers.aead import AESGCM
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

MAGIC = b"RustForge-artifact\x01"
KEM_END = len(MAGIC) + 1568  # ML-KEM-1024 ciphertext
HEADER_SIZE = KEM_END + 12  # GCM nonce
SIGNATURE_SIZE = 4627  # ML-DSA-87
MAX_PAYLOAD = 256 * 1024 * 1024
OVERHEAD = HEADER_SIZE + 16 + SIGNATURE_SIZE  # includes GCM tag


def publish(path, data):
    # Publish only complete files. Hard linking fails if the destination exists.
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(data)
            tmp.close()
            os.link(tmp.name, path)
        finally:
            os.unlink(tmp.name)


def keygen(role, directory):
    key = (MLKEM1024PrivateKey if role == "recipient" else MLDSA87PrivateKey).generate()
    directory.mkdir(mode=0o700)
    publish(
        directory / "private.pem",
        key.private_bytes(
            pem.Encoding.PEM, pem.PrivateFormat.PKCS8, pem.NoEncryption()
        ),
    )
    publish(
        directory / "public.pem",
        key.public_key().public_bytes(
            pem.Encoding.PEM, pem.PublicFormat.SubjectPublicKeyInfo
        ),
    )


def cipher(secret):
    key = HKDF(algorithm=hashes.SHA256(), length=32, salt=None, info=MAGIC).derive(
        secret
    )
    return AESGCM(key)


def seal(data, recipient, signer):
    secret, capsule = recipient.encapsulate()
    nonce = os.urandom(12)
    header = MAGIC + capsule + nonce
    body = header + cipher(secret).encrypt(nonce, data, header)
    return body + signer.sign(body)


def unseal(package, recipient, signer):
    if len(package) < OVERHEAD or not package.startswith(MAGIC):
        raise ValueError("invalid or unsupported artifact format")
    body = package[:-SIGNATURE_SIZE]
    signer.verify(package[-SIGNATURE_SIZE:], body)
    header = body[:HEADER_SIZE]
    secret = recipient.decapsulate(header[len(MAGIC) : KEM_END])
    return cipher(secret).decrypt(header[KEM_END:], body[HEADER_SIZE:], header)


def transform(args):
    sealing = args.command == "seal"
    private = pem.load_pem_private_key(args.private.read_bytes(), password=None)
    public = pem.load_pem_public_key(args.public.read_bytes())
    expected = (
        (MLDSA87PrivateKey, MLKEM1024PublicKey)
        if sealing
        else (MLKEM1024PrivateKey, MLDSA87PublicKey)
    )
    if not isinstance(private, expected[0]) or not isinstance(public, expected[1]):
        raise TypeError("incorrect key types for " + args.command)

    limit = MAX_PAYLOAD if sealing else MAX_PAYLOAD + OVERHEAD
    with args.input.open("rb") as source:
        data = source.read(limit + 1)
    if len(data) > limit:
        raise ValueError("artifact exceeds the 256 MiB payload limit")
    result = seal(data, public, private) if sealing else unseal(data, private, public)
    publish(args.output, result)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    generate = commands.add_parser(
        "keygen", help="create a key pair in a new directory"
    )
    generate.add_argument("role", choices=["recipient", "signer"])
    generate.add_argument("directory", type=Path)
    for name, private, public in [
        ("seal", "--signing-key", "--recipient-key"),
        ("unseal", "--decryption-key", "--verification-key"),
    ]:
        command = commands.add_parser(name)
        command.add_argument("input", type=Path)
        command.add_argument("output", type=Path)
        command.add_argument(private, dest="private", required=True, type=Path)
        command.add_argument(public, dest="public", required=True, type=Path)
    args = parser.parse_args()
    try:
        if args.command == "keygen":
            keygen(args.role, args.directory)
        else:
            transform(args)
    except (InvalidSignature, InvalidTag):
        parser.error("artifact authentication failed; check the file and keys")
    except (OSError, ValueError, TypeError, UnsupportedAlgorithm) as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
