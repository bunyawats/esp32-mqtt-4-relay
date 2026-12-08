#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11,<3.15"
# dependencies = ["bleak>=0.22"]
# ///
"""Configure the relay board over BLE from a computer (docs/ble-config.md).

Open the window first: hold IO0 on the board for 3 s. A phone that is still connected keeps the
board from advertising, so disconnect it. On first use the OS asks for the passkey (`ble_passkey`
in cfg.toml) and bonds; on macOS, also allow Bluetooth access for the terminal app.

    uv run tools/ble_config.py scan
    uv run tools/ble_config.py info
    uv run tools/ble_config.py set '{"mqtt_client_id":"esp32-relay-ble"}'
"""

import argparse
import asyncio
import json
import sys

from bleak import BleakClient, BleakScanner

SERVICE = "5e2a0000-7c1b-4d0e-9a51-3f7b2c8d1e00"
INFO = "5e2a0001-7c1b-4d0e-9a51-3f7b2c8d1e00"
SETTINGS = "5e2a0002-7c1b-4d0e-9a51-3f7b2c8d1e00"
RESULT = "5e2a0003-7c1b-4d0e-9a51-3f7b2c8d1e00"
NAME_PREFIX = "relay-setup-"


async def find(name: str | None, timeout: float):
    def match(device, adv):
        local = adv.local_name or device.name or ""
        if name:
            return local == name
        return local.startswith(NAME_PREFIX) or SERVICE in adv.service_uuids

    device = await BleakScanner.find_device_by_filter(match, timeout=timeout)
    if device is None:
        sys.exit(f"No {name or NAME_PREFIX + '*'} found in {timeout:.0f}s. Is the window open "
                 "(hold IO0 for 3 s) and no phone connected?")
    return device


async def read_with_retries(client: BleakClient, uuid: str, attempts: int = 4) -> bytes:
    """The first encrypted read triggers pairing, which can outlast bleak's read timeout while
    the passkey dialog is open."""
    for attempt in range(1, attempts + 1):
        try:
            return await client.read_gatt_char(uuid)
        except TimeoutError:
            if attempt == attempts:
                raise
            print(f"  read timed out (attempt {attempt}/{attempts}), still waiting for pairing...")


async def scan(timeout: float):
    found = await BleakScanner.discover(timeout=timeout, return_adv=True)
    rows = [(adv.local_name or d.name or "?", d.address, adv.rssi)
            for d, adv in found.values()
            if (adv.local_name or d.name or "").startswith(NAME_PREFIX)
            or SERVICE in adv.service_uuids]
    if not rows:
        print("No relay boards advertising.")
    for name, address, rssi in rows:
        print(f"{name}  {address}  rssi={rssi}")


async def run(args):
    if args.command == "scan":
        return await scan(args.timeout)

    device = await find(args.name, args.timeout)
    print(f"Connecting to {device.name} ({device.address})...")
    async with BleakClient(device, timeout=args.timeout) as client:
        print(f"Connected, MTU {client.mtu_size}")
        print("Reading info (the first time, enter the passkey in the OS pairing dialog)...")
        info = json.loads(await read_with_retries(client, INFO))
        print("info:", json.dumps(info, indent=2))
        if args.command == "info":
            return

        results: asyncio.Queue = asyncio.Queue()
        await client.start_notify(RESULT, lambda _, data: results.put_nowait(bytes(data)))
        payload = args.json.encode()
        json.loads(payload)  # catch typos before sending
        print(f"Writing {len(payload)} bytes to settings: {args.json}")
        await client.write_gatt_char(SETTINGS, payload, response=True)
        try:
            result = await asyncio.wait_for(results.get(), timeout=5)
        except TimeoutError:
            sys.exit("No result notification within 5 s")
        print("result:", result.decode())
        if json.loads(result).get("status") == "saved":
            print("Saved; the board restarts with the new settings.")


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--name", help="exact advertised name, e.g. relay-setup-7740")
    parser.add_argument("--timeout", type=float, default=15, help="scan/connect timeout (s)")
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("scan", help="list boards with an open configuration window")
    sub.add_parser("info", help="read and print info")
    p = sub.add_parser("set", help="write a JSON settings patch and print the result")
    p.add_argument("json", help='e.g. \'{"mqtt_host":"mqtt-broker.local"}\'')
    asyncio.run(run(parser.parse_args()))


if __name__ == "__main__":
    main()
