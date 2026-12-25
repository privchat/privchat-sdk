#!/usr/bin/env python3
"""Transparent TLS pass-through; only test sender downstream can be blackholed."""
import asyncio
import pathlib
import re
import sys

directory = pathlib.Path(sys.argv[1])
listen = int(sys.argv[2])
target = int(sys.argv[3])
armed = False


def recovery_gate():
    # Only the server's isolated two-Gate Raft fixture has these files.
    # The sender goes through this proxy to Gate 0. Pin recovery to Gate 1.
    if not (directory / "node-1" / "raft.wal").is_file():
        return
    ports = []
    for node in ("gate-0", "gate-1"):
        config = (directory / f"{node}.toml").read_text()
        tcp = re.findall(r'^tcp = "127[.]0[.]0[.]1:([0-9]+)"$', config, re.M)
        if len(tcp) != 1 or not 0 < int(tcp[0]) <= 65535:
            raise RuntimeError("expected exactly one local Gate TCP listener")
        ports.append(int(tcp[0]))
    if ports[0] != target or ports[1] in (target, listen):
        raise RuntimeError("fault and recovery must use distinct Gates")
    (directory / "recovery-gate").write_text(str(ports[1]))


async def arm():
    global armed
    while not (directory / "arm").exists():
        await asyncio.sleep(0.025)
    armed = True
    (directory / "armed").touch()


async def copy(reader, writer, downstream):
    while data := await reader.read(65536):
        if downstream and armed:
            (directory / "dropped-downstream").touch()
        else:
            writer.write(data)
            await writer.drain()


async def handle(client_reader, client_writer):
    server_writer = None
    try:
        server_reader, server_writer = await asyncio.open_connection("127.0.0.1", target)
        pipes = [
            asyncio.create_task(copy(client_reader, server_writer, False)),
            asyncio.create_task(copy(server_reader, client_writer, True)),
        ]
        _, pending = await asyncio.wait(pipes, return_when=asyncio.FIRST_COMPLETED)
        for task in pending:
            task.cancel()
        await asyncio.gather(*pipes, return_exceptions=True)
    finally:
        client_writer.close()
        if server_writer is not None:
            server_writer.close()


async def main():
    recovery_gate()
    server = await asyncio.start_server(handle, "127.0.0.1", listen)
    (directory / "proxy-ready").touch()
    async with server:
        await asyncio.gather(server.serve_forever(), arm())


asyncio.run(main())
