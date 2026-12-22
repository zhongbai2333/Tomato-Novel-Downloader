"""Exercise the shipped reqwest/rustls client against a local HTTPS proxy stub."""

import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import sys
import tempfile


def check_handshake(listener, context):
    conn, _ = listener.accept()
    with conn:
        conn.settimeout(10)
        with conn.makefile("rb") as stream:
            if not stream.readline().startswith(b"CONNECT api.github.com:443 "):
                raise RuntimeError("Expected the release check's HTTPS tunnel")
            while stream.readline().strip():
                pass
        conn.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        try:
            with context.wrap_socket(conn, server_side=True):
                raise RuntimeError("Client accepted an untrusted test certificate")
        except ssl.SSLError as error:
            # The client must generate its key share and process ServerHello
            # before rejecting our self-signed certificate.
            if error.reason != "TLSV1_ALERT_UNKNOWN_CA":
                raise


def main(command, binary):
    with tempfile.TemporaryDirectory() as tmp, socket.create_server(("127.0.0.1", 0)) as listener:
        listener.settimeout(15)
        proxy = f"http://127.0.0.1:{listener.getsockname()[1]}"
        executable = shutil.copy2(binary, Path(tmp) / "downloader")
        subprocess.run([
            "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
            "-nodes", "-subj", "/CN=api.github.com", "-addext", "basicConstraints=CA:FALSE",
            "-addext", "subjectAltName=DNS:api.github.com", "-days", "1",
            "-keyout", "key.pem", "-out", "cert.pem",
        ], cwd=tmp, check=True)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.minimum_version = ssl.TLSVersion.TLSv1_3
        context.set_ecdh_curve("X25519")
        context.load_cert_chain(Path(tmp) / "cert.pem", Path(tmp) / "key.pem")

        # Use a temporary copy and stop before any HTTP response or update.
        with subprocess.Popen(
            [*command, executable, "--self-update"], cwd=tmp,
            env={"PATH": os.environ["PATH"], "HOME": tmp, "HTTPS_PROXY": proxy},
            stdin=subprocess.DEVNULL,
        ) as process:
            try:
                check_handshake(listener, context)
                if process.wait(timeout=10) != 1:
                    raise RuntimeError(f"Unexpected client exit: {process.returncode}")
            finally:
                if process.poll() is None:
                    process.kill()
        print("PASS: TLS 1.3 / X25519 reached certificate verification and rejected the test CA")


if __name__ == "__main__":
    main(sys.argv[1:-1], sys.argv[-1])
