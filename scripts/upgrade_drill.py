#!/usr/bin/env python3
"""Upgrade drill: rehearse a runtime upgrade without waiting for one.

A JSON-RPC proxy (WebSocket and HTTP, like the node) in front of a node. After
`--after` seconds it answers every `state_getRuntimeVersion` with `--spec` as the spec
version, as the chain would after a runtime upgrade; everything else passes through.

    pip install aiohttp
    python3 scripts/upgrade_drill.py --node 127.0.0.1:9944 --listen 9955 --after 300
    dtaostats-native serve --rpc ws://127.0.0.1:9955 ...

Expected from `serve`: normal output until the switch, then the output stays at its last
block with `meta.stale = true` (plus `stale_reason` and `stale_command`), the process
stays up, and `dtaostats-native health` fails. A restart while the proxy still reports
the new version loads no state and keeps the output frozen. See DESIGN.md, "Runtime
upgrades".
"""
import argparse
import asyncio
import json
import time

from aiohttp import ClientSession, WSMsgType, web


class Drill:
    def __init__(self, node: str, after: float, spec: int):
        self.node, self.after, self.spec = node, after, spec
        self.t0 = time.monotonic()

    def switched(self) -> bool:
        return time.monotonic() - self.t0 >= self.after

    def rewrite(self, text: str, methods: dict) -> str:
        data = json.loads(text)
        changed = False
        for item in data if isinstance(data, list) else [data]:
            method = methods.pop(item.get("id"), None)
            result = item.get("result")
            if self.switched() and method == "state_getRuntimeVersion" and isinstance(result, dict):
                result["specVersion"] = self.spec
                changed = True
        return json.dumps(data) if changed else text

    @staticmethod
    def remember(text: str, methods: dict) -> None:
        data = json.loads(text)
        for item in data if isinstance(data, list) else [data]:
            if "id" in item and "method" in item:
                methods[item["id"]] = item["method"]

    async def handle(self, request: web.Request) -> web.StreamResponse:
        if request.headers.get("Upgrade", "").lower() == "websocket":
            return await self.websocket(request)
        body = await request.text()
        methods: dict = {}
        self.remember(body, methods)
        async with ClientSession() as session:
            async with session.post(f"http://{self.node}", data=body,
                                    headers={"Content-Type": "application/json"}) as r:
                text = await r.text()
        return web.Response(text=self.rewrite(text, methods), content_type="application/json")

    async def websocket(self, request: web.Request) -> web.StreamResponse:
        client = web.WebSocketResponse(max_msg_size=0)
        await client.prepare(request)
        methods: dict = {}
        async with ClientSession() as session:
            async with session.ws_connect(f"ws://{self.node}", max_msg_size=0) as node:
                async def up():
                    async for msg in client:
                        if msg.type != WSMsgType.TEXT:
                            break
                        self.remember(msg.data, methods)
                        await node.send_str(msg.data)

                async def down():
                    async for msg in node:
                        if msg.type != WSMsgType.TEXT:
                            break
                        await client.send_str(self.rewrite(msg.data, methods))

                tasks = [asyncio.create_task(up()), asyncio.create_task(down())]
                await asyncio.wait(tasks, return_when=asyncio.FIRST_COMPLETED)
                for task in tasks:
                    task.cancel()
        return client


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--node", default="127.0.0.1:9944", help="node host:port to forward to")
    ap.add_argument("--listen", type=int, default=9955, help="local port to serve on")
    ap.add_argument("--after", type=float, default=300, help="seconds until the switch")
    ap.add_argument("--spec", type=int, default=498, help="spec version reported afterwards")
    args = ap.parse_args()
    drill = Drill(args.node, args.after, args.spec)
    app = web.Application(client_max_size=64 * 2**20)
    app.router.add_route("*", "/", drill.handle)
    print(f"proxy on 127.0.0.1:{args.listen} -> {args.node}; "
          f"spec_version {args.spec} reported after {args.after:.0f} s", flush=True)
    web.run_app(app, host="127.0.0.1", port=args.listen, print=None)


if __name__ == "__main__":
    main()
