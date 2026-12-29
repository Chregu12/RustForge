#!/usr/bin/env python3
"""Local byte forwarding for a QEMU user-mode listener with a backlog of one.

TLS stays end-to-end. Only establishment of a new upstream connection is
serialized. Wait for a byte from the guest to know that it accepted the socket.
There is no TLS termination, request inspection, replay or protocol fallback.
"""
import argparse
import asyncio
from contextlib import suppress
import ipaddress
import signal
import socket

LOOPBACK = "127.0.0.1"
HANDSHAKE = 8
IDLE = 120


async def forward(reader, writer):
    while True:
        chunk = await asyncio.wait_for(reader.read(65536), IDLE)
        if not chunk:
            if writer.can_write_eof():
                writer.write_eof()
                await asyncio.wait_for(writer.drain(), IDLE)
            return
        writer.write(chunk)
        await asyncio.wait_for(writer.drain(), IDLE)


class Ingress:
    def __init__(self, backend):
        self.backend = backend
        self.accepted = asyncio.Lock()
        self.active = set()

    async def serve(self, reader, writer):
        current = asyncio.current_task()
        upstream = None
        copies = []
        try:
            peer = writer.get_extra_info("peername")
            if len(self.active) >= 128 or not peer or not ipaddress.ip_address(peer[0]).is_loopback:
                return
            self.active.add(current)
            first = await asyncio.wait_for(reader.readexactly(1), HANDSHAKE)
            # Keep clients which send nothing out of the establishment queue.
            async def open_upstream():
                nonlocal upstream
                async with self.accepted:
                    remote, upstream = await asyncio.open_connection(
                        LOOPBACK, self.backend, family=socket.AF_INET)
                    upstream.write(first)
                    await upstream.drain()
                    # TLS records can be fragmented. Pump the rest of the
                    # client's stream before waiting for the server response.
                    copies.append(asyncio.create_task(forward(reader, upstream)))
                    data = await remote.read(65536)
                    if not data:
                        raise ConnectionError("Guest closed the stream during setup")
                    return remote, data

            remote, response = await asyncio.wait_for(open_upstream(), HANDSHAKE)
            writer.write(response)
            await asyncio.wait_for(writer.drain(), HANDSHAKE)
            copies.append(asyncio.create_task(forward(remote, writer)))
            await asyncio.gather(*copies)
        except (OSError, asyncio.TimeoutError, asyncio.IncompleteReadError):
            # Fail closed. A failed connection cannot be replayed to a new peer.
            pass
        finally:
            for task in copies:
                task.cancel()
            for stream in (upstream, writer):
                if stream is not None:
                    stream.close()
            if copies:
                await asyncio.gather(*copies, return_exceptions=True)
            self.active.discard(current)


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=28443)
    parser.add_argument("--backend", type=int, default=28444)
    args = parser.parse_args()
    if args.port == args.backend or not all(1024 <= p <= 65535 for p in (args.port, args.backend)):
        parser.error("Select distinct unprivileged loopback ports")
    handler = Ingress(args.backend)
    loop = asyncio.get_running_loop()
    stop = asyncio.Event()
    for sig in (signal.SIGINT, signal.SIGTERM):
        loop.add_signal_handler(sig, stop.set)
    server = await asyncio.start_server(handler.serve, LOOPBACK, args.port, backlog=128)
    async with server:
        print(f"Ready on {LOOPBACK}:{args.port}", flush=True)
        await stop.wait()
    tasks = list(handler.active)
    for task in tasks:
        task.cancel()
    if tasks:
        await asyncio.gather(*tasks, return_exceptions=True)


if __name__ == "__main__":
    with suppress(KeyboardInterrupt):
        asyncio.run(main())
