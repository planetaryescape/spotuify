import asyncio
import json
import sys
from contextlib import asynccontextmanager


@asynccontextmanager
async def client():
    process = await asyncio.create_subprocess_exec(
        sys.argv[1], "daemon", "connect",
        stdin=asyncio.subprocess.PIPE, stdout=asyncio.subprocess.PIPE,
        limit=16 * 1024 * 1024 + 1,
    )
    try:
        yield process
    finally:
        process.stdin.close()
        try:
            await asyncio.wait_for(process.wait(), 5)
        except asyncio.TimeoutError:
            process.kill()
            await process.wait()
            raise
        assert process.returncode == 0, process.returncode


async def request(process, command, **fields):
    message = {"id": 1, "source": "tui", "payload": {"type": "Request", "cmd": command, **fields}}
    process.stdin.write(json.dumps(message).encode() + b"\n")
    await process.stdin.drain()
    while True:
        reply = json.loads(await asyncio.wait_for(process.stdout.readline(), 5))
        if reply["payload"]["type"] == "Response":
            assert reply["id"] == message["id"], reply
            return reply["payload"]["Ok"]["data"]


async def fps(process):
    return (await request(process, "get-viz-status"))["diagnostics"]["target_fps"]


async def main():
    async with client() as background:
        await request(background, "subscribe-events")
        full = await fps(background)
        async with client() as foreground:
            await request(foreground, "subscribe-events")
            await request(foreground, "set-viz-focus", focused=True)
            await request(background, "set-viz-focus", focused=False)
            assert await fps(background) == full
        for _ in range(50):
            if await fps(background) < full:
                break
            await asyncio.sleep(0.02)
        else:
            raise AssertionError("disconnect did not release the focused window's vote")
        await request(background, "set-viz-focus", focused=True)
        assert await fps(background) == full


asyncio.run(asyncio.wait_for(main(), 30))
