# The VM test's stand-ins for a desktop session, on the user's session bus.
#
#   notifyd       a notification server that answers and records: one JSON
#                 line per Notify call, appended to $XDG_RUNTIME_DIR/notifications.jsonl
#   tray          the daemon's tray item as JSON: its menu labels and tooltip
#   click LABEL   activate the enabled menu entry labelled LABEL
#
# The tray item needs no StatusNotifierWatcher to be reachable: ksni owns its
# bus name and serves the menu either way, so `click` sends exactly the
# dbusmenu event a tray host sends when the entry is clicked.
import asyncio
import json
import os
import sys

from dbus_next import Message, MessageType, Variant
from dbus_next.aio import MessageBus
from dbus_next.service import ServiceInterface, method

LOG = os.path.join(os.environ["XDG_RUNTIME_DIR"], "notifications.jsonl")


class Notifications(ServiceInterface):
    def __init__(self):
        super().__init__("org.freedesktop.Notifications")
        self.last_id = 0

    @method()
    def GetCapabilities(self) -> "as":
        return ["actions", "body"]

    @method()
    def GetServerInformation(self) -> "ssss":
        return ["apply-ctl", "nixos-update-manager", "1", "1.2"]

    @method()
    def Notify(
        self,
        app_name: "s",
        replaces_id: "u",
        app_icon: "s",
        summary: "s",
        body: "s",
        actions: "as",
        hints: "a{sv}",
        expire_timeout: "i",
    ) -> "u":
        self.last_id += 1
        with open(LOG, "a") as log:
            record = {"id": self.last_id, "summary": summary, "body": body}
            log.write(json.dumps(record) + "\n")
        return replaces_id or self.last_id

    @method()
    def CloseNotification(self, id: "u"):
        pass


async def notifyd():
    bus = await MessageBus().connect()
    bus.export("/org/freedesktop/Notifications", Notifications())
    await bus.request_name("org.freedesktop.Notifications")
    await bus.wait_for_disconnect()


async def call(bus, **kwargs):
    reply = await bus.call(Message(**kwargs))
    if reply.message_type == MessageType.ERROR:
        raise SystemExit(f"{kwargs['member']}: {reply.error_name}: {reply.body}")
    return reply.body


async def tray_name(bus):
    (names,) = await call(
        bus,
        destination="org.freedesktop.DBus",
        path="/org/freedesktop/DBus",
        interface="org.freedesktop.DBus",
        member="ListNames",
    )
    items = [n for n in names if n.startswith("org.kde.StatusNotifierItem-")]
    if len(items) != 1:
        raise SystemExit(f"expected one tray item, found {items}")
    return items[0]


def flatten(node, out):
    item_id, props, children = node
    label = props.get("label")
    if label is not None:
        enabled = props.get("enabled")
        out.append(
            {
                "id": item_id,
                "label": label.value,
                "enabled": True if enabled is None else enabled.value,
            }
        )
    for child in children:
        flatten(child.value, out)
    return out


async def menu(bus, name):
    _, layout = await call(
        bus,
        destination=name,
        path="/MenuBar",
        interface="com.canonical.dbusmenu",
        member="GetLayout",
        signature="iias",
        body=[0, -1, []],
    )
    return flatten(layout, [])


async def tray():
    bus = await MessageBus().connect()
    name = await tray_name(bus)
    (tooltip,) = await call(
        bus,
        destination=name,
        path="/StatusNotifierItem",
        interface="org.freedesktop.DBus.Properties",
        member="Get",
        signature="ss",
        body=["org.kde.StatusNotifierItem", "ToolTip"],
    )
    items = await menu(bus, name)
    print(
        json.dumps(
            {
                "name": name,
                "labels": [i["label"] for i in items],
                "tooltip": tooltip.value[3],
            }
        )
    )


async def click(label):
    bus = await MessageBus().connect()
    name = await tray_name(bus)
    matches = [i for i in await menu(bus, name) if i["label"] == label]
    if not matches or not matches[0]["enabled"]:
        raise SystemExit(f"no enabled menu entry {label!r}")
    await call(
        bus,
        destination=name,
        path="/MenuBar",
        interface="com.canonical.dbusmenu",
        member="Event",
        signature="isvu",
        body=[matches[0]["id"], "clicked", Variant("s", ""), 0],
    )


def main():
    command, *args = sys.argv[1:]
    if command == "notifyd":
        asyncio.run(notifyd())
    elif command == "tray":
        asyncio.run(tray())
    elif command == "click":
        asyncio.run(click(*args))
    else:
        raise SystemExit(f"unknown command {command}")


main()
