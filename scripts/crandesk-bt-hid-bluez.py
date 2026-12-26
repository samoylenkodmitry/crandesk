#!/usr/bin/env python3
"""BlueZ 5.x Bluetooth HID Device helper for `crandesk-bt-hid`.

Supports TWO modes:
  1. BLE HOGP (default, `--ble`): registers a standard Bluetooth Low Energy HID-over-GATT
     (`0x1812` + `0x180F` Battery + `0x180A` Device Info) peripheral + `LEAdvertisement1`
     + `Agent1` (`NoInputNoOutput`) with BlueZ. Coexists peacefully with normal BlueZ
     mice/keyboards/headphones (does NOT conflict with BlueZ's `input` plugin!).
  2. Classic BR/EDR (`--classic`): registers SDP Profile `0x1124` + L2CAP PSM 17/19.

Both modes expose the exact same Combo Mouse + Keyboard + Consumer Control HID descriptor
as `crandesk-bt-hid` and forward length-prefixed `0xA1 <report_id> <payload...>` frames
received on stdin at sub-10 ms latency to a paired iPhone/iPad (with AssistiveTouch on).

Usage on a Linux host with BlueZ (desktop Linux, SBC, or CranOS Linux):
  sudo systemctl start bluetooth
  sudo crandesk-bt-hid --bluez-helper scripts/crandesk-bt-hid-bluez.py
  # Then pair "CranDesk HID" once in iPhone Settings -> Bluetooth.
"""

import argparse
import socket
import sys
import threading
import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

BLUEZ_SERVICE = "org.bluez"
DBUS_OM_IFACE = "org.freedesktop.DBus.ObjectManager"
DBUS_PROP_IFACE = "org.freedesktop.DBus.Properties"
ADAPTER_IFACE = "org.bluez.Adapter1"
GATT_MANAGER_IFACE = "org.bluez.GattManager1"
GATT_SERVICE_IFACE = "org.bluez.GattService1"
GATT_CHRC_IFACE = "org.bluez.GattCharacteristic1"
GATT_DESC_IFACE = "org.bluez.GattDescriptor1"
LE_ADV_MANAGER_IFACE = "org.bluez.LEAdvertisingManager1"
LE_ADV_IFACE = "org.bluez.LEAdvertisement1"
AGENT_MANAGER_IFACE = "org.bluez.AgentManager1"
AGENT_IFACE = "org.bluez.Agent1"

PSM_CTRL = 17
PSM_INTR = 19
HID_UUID = "00001124-0000-1000-8000-00805f9b34fb"

# Exact match of `crandesk_bt_hid::COMBO_HID_REPORT_DESCRIPTOR`
HID_REPORT_DESC_HEX = (
    "05010906a1018501050719e029e715002501750195088102950175088101"
    "95067508150025650507190029658100c0"
    "05010902a10185020901a100050919012905150025019505750181029501"
    "7503810105010930093109381581257f750895038106050c0a380295018106c0c0"
    "050c0901a101850319002aff03150026ff03751095018100c0"
)
HID_REPORT_DESC_BYTES = bytes.fromhex(HID_REPORT_DESC_HEX)


def find_adapter(bus):
    om = dbus.Interface(bus.get_object(BLUEZ_SERVICE, "/"), DBUS_OM_IFACE)
    objects = om.GetManagedObjects()
    for path, ifaces in objects.items():
        if GATT_MANAGER_IFACE in ifaces and ADAPTER_IFACE in ifaces:
            return path
    for path, ifaces in objects.items():
        if ADAPTER_IFACE in ifaces:
            return path
    raise RuntimeError("No Bluetooth adapter found in BlueZ")


def configure_adapter(bus, adapter_path, alias="CranDesk HID", discoverable=True):
    props = dbus.Interface(bus.get_object(BLUEZ_SERVICE, adapter_path), DBUS_PROP_IFACE)
    for k, v in [
        ("Powered", dbus.Boolean(True)),
        ("Alias", dbus.String(alias)),
        ("Pairable", dbus.Boolean(True)),
        ("PairableTimeout", dbus.UInt32(0)),
    ]:
        try:
            props.Set(ADAPTER_IFACE, k, v)
        except Exception as exc:
            sys.stderr.write(f"[crandesk-bt-hid-bluez] warn setting {k}: {exc}\n")
    if discoverable:
        try:
            props.Set(ADAPTER_IFACE, "DiscoverableTimeout", dbus.UInt32(0))
            props.Set(ADAPTER_IFACE, "Discoverable", dbus.Boolean(True))
        except Exception:
            pass


class AutoPairAgent(dbus.service.Object):
    """Just-Works pairing agent so iOS pairs cleanly without interactive terminal prompts."""

    @dbus.service.method(AGENT_IFACE, in_signature="", out_signature="")
    def Release(self):
        pass

    @dbus.service.method(AGENT_IFACE, in_signature="os", out_signature="")
    def AuthorizeService(self, device, uuid):
        pass

    @dbus.service.method(AGENT_IFACE, in_signature="o", out_signature="s")
    def RequestPinCode(self, device):
        return "0000"

    @dbus.service.method(AGENT_IFACE, in_signature="o", out_signature="u")
    def RequestPasskey(self, device):
        return dbus.UInt32(0)

    @dbus.service.method(AGENT_IFACE, in_signature="ouq", out_signature="")
    def DisplayPasskey(self, device, passkey, entered):
        pass

    @dbus.service.method(AGENT_IFACE, in_signature="os", out_signature="")
    def DisplayPinCode(self, device, pincode):
        pass

    @dbus.service.method(AGENT_IFACE, in_signature="ou", out_signature="")
    def RequestConfirmation(self, device, passkey):
        pass

    @dbus.service.method(AGENT_IFACE, in_signature="o", out_signature="")
    def RequestAuthorization(self, device):
        pass

    @dbus.service.method(AGENT_IFACE, in_signature="", out_signature="")
    def Cancel(self):
        pass


def register_agent(bus):
    path = "/org/crandesk/agent"
    agent = AutoPairAgent(bus, path)
    mgr = dbus.Interface(bus.get_object(BLUEZ_SERVICE, "/org/bluez"), AGENT_MANAGER_IFACE)
    try:
        mgr.RegisterAgent(path, "NoInputNoOutput")
        mgr.RequestDefaultAgent(path)
    except Exception as exc:
        sys.stderr.write(f"[crandesk-bt-hid-bluez] agent registration note: {exc}\n")
    return agent


# ---------------------------------------------------------------------------
# Mode 1: BLE HOGP (HID over GATT — 0x1812 + 0x180F + 0x180A)
# ---------------------------------------------------------------------------

class GattApplication(dbus.service.Object):
    def __init__(self, bus, path="/org/crandesk/gatt"):
        self.path = path
        self.services = []
        super().__init__(bus, path)

    def add_service(self, svc):
        self.services.append(svc)

    @dbus.service.method(DBUS_OM_IFACE, out_signature="a{oa{sa{sv}}}")
    def GetManagedObjects(self):
        resp = {}
        for svc in self.services:
            resp[svc.get_path()] = svc.get_properties()
            for chrc in svc.characteristics:
                resp[chrc.get_path()] = chrc.get_properties()
                for desc in chrc.descriptors:
                    resp[desc.get_path()] = desc.get_properties()
        return resp


class GattService(dbus.service.Object):
    def __init__(self, bus, path, uuid, primary=True):
        self.path = path
        self.uuid = uuid
        self.primary = primary
        self.characteristics = []
        super().__init__(bus, path)

    def get_path(self):
        return dbus.ObjectPath(self.path)

    def add_characteristic(self, chrc):
        self.characteristics.append(chrc)

    def get_properties(self):
        return {
            GATT_SERVICE_IFACE: {
                "UUID": self.uuid,
                "Primary": dbus.Boolean(self.primary),
                "Characteristics": dbus.Array(
                    [c.get_path() for c in self.characteristics], signature="o"
                ),
            }
        }

    @dbus.service.method(DBUS_PROP_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return self.get_properties().get(interface, {})


class GattCharacteristic(dbus.service.Object):
    def __init__(self, bus, path, uuid, flags, service, value=b""):
        self.path = path
        self.uuid = uuid
        self.flags = flags
        self.service = service
        self.descriptors = []
        self.value = [dbus.Byte(b) for b in value]
        self.notifying = False
        super().__init__(bus, path)

    def get_path(self):
        return dbus.ObjectPath(self.path)

    def add_descriptor(self, desc):
        self.descriptors.append(desc)

    def get_properties(self):
        return {
            GATT_CHRC_IFACE: {
                "Service": self.service.get_path(),
                "UUID": self.uuid,
                "Flags": dbus.Array(self.flags, signature="s"),
                "Descriptors": dbus.Array(
                    [d.get_path() for d in self.descriptors], signature="o"
                ),
            }
        }

    @dbus.service.method(DBUS_PROP_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return self.get_properties().get(interface, {})

    @dbus.service.method(GATT_CHRC_IFACE, in_signature="a{sv}", out_signature="ay")
    def ReadValue(self, options):
        return dbus.Array(self.value, signature="y")

    @dbus.service.method(GATT_CHRC_IFACE, in_signature="aya{sv}")
    def WriteValue(self, value, options):
        self.value = list(value)

    @dbus.service.method(GATT_CHRC_IFACE)
    def StartNotify(self):
        self.notifying = True
        sys.stderr.write(f"[crandesk-bt-hid-bluez] BLE notify ON for {self.path}\n")
        sys.stderr.flush()

    @dbus.service.method(GATT_CHRC_IFACE)
    def StopNotify(self):
        self.notifying = False

    @dbus.service.signal(DBUS_PROP_IFACE, signature="sa{sv}as")
    def PropertiesChanged(self, interface, changed, invalidated):
        pass

    def notify_bytes(self, payload: bytes):
        if not self.notifying:
            return
        arr = dbus.Array([dbus.Byte(b) for b in payload], signature="y")
        self.value = list(arr)
        self.PropertiesChanged(GATT_CHRC_IFACE, {"Value": arr}, [])


class GattDescriptor(dbus.service.Object):
    def __init__(self, bus, path, uuid, flags, chrc, value=b""):
        self.path = path
        self.uuid = uuid
        self.flags = flags
        self.chrc = chrc
        self.value = [dbus.Byte(b) for b in value]
        super().__init__(bus, path)

    def get_path(self):
        return dbus.ObjectPath(self.path)

    def get_properties(self):
        return {
            GATT_DESC_IFACE: {
                "Characteristic": self.chrc.get_path(),
                "UUID": self.uuid,
                "Flags": dbus.Array(self.flags, signature="s"),
            }
        }

    @dbus.service.method(DBUS_PROP_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        return self.get_properties().get(interface, {})

    @dbus.service.method(GATT_DESC_IFACE, in_signature="a{sv}", out_signature="ay")
    def ReadValue(self, options):
        return dbus.Array(self.value, signature="y")


class HidAdvertisement(dbus.service.Object):
    def __init__(self, bus, path="/org/crandesk/adv", local_name="CranDesk HID"):
        self.path = path
        self.local_name = local_name
        super().__init__(bus, path)

    def get_path(self):
        return dbus.ObjectPath(self.path)

    @dbus.service.method(DBUS_PROP_IFACE, in_signature="s", out_signature="a{sv}")
    def GetAll(self, interface):
        if interface != LE_ADV_IFACE:
            return {}
        return {
            "Type": dbus.String("peripheral"),
            "ServiceUUIDs": dbus.Array(["1812"], signature="s"),
            "LocalName": dbus.String(self.local_name),
            # 0x03C0 = Generic Human Interface Device (Combo Keyboard + Mouse)
            "Appearance": dbus.UInt16(0x03C0),
            "Discoverable": dbus.Boolean(True),
        }

    @dbus.service.method(LE_ADV_IFACE, in_signature="", out_signature="")
    def Release(self):
        pass


def run_ble_hogp(alias="CranDesk HID"):
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus()
    adapter_path = find_adapter(bus)
    configure_adapter(bus, adapter_path, alias=alias, discoverable=True)
    _agent = register_agent(bus)

    app = GattApplication(bus)

    # 1. Device Information Service (0x180A) — required by Apple BLE HID guidelines
    dis = GattService(bus, "/org/crandesk/gatt/dis", "180a", True)
    dis.add_characteristic(
        GattCharacteristic(bus, "/org/crandesk/gatt/dis/mfr", "2a29", ["read"], dis, b"CranDesk")
    )
    dis.add_characteristic(
        GattCharacteristic(
            bus,
            "/org/crandesk/gatt/dis/pnp",
            "2a50",
            ["read"],
            dis,
            # Vendor ID Source=USB(2), VID=0x1D6B, PID=0x0246, Version=0x0100
            bytes([0x02, 0x6B, 0x1D, 0x46, 0x02, 0x00, 0x01]),
        )
    )
    app.add_service(dis)

    # 2. Battery Service (0x180F)
    bas = GattService(bus, "/org/crandesk/gatt/bas", "180f", True)
    bas.add_characteristic(
        GattCharacteristic(
            bus, "/org/crandesk/gatt/bas/lvl", "2a19", ["read", "notify"], bas, bytes([100])
        )
    )
    app.add_service(bas)

    # 3. Human Interface Device Service (0x1812)
    hid = GattService(bus, "/org/crandesk/gatt/hid", "1812", True)
    hid.add_characteristic(
        GattCharacteristic(
            bus,
            "/org/crandesk/gatt/hid/info",
            "2a4a",
            ["read"],
            hid,
            bytes([0x11, 0x01, 0x00, 0x02]),  # HID 1.11, NormallyConnectable
        )
    )
    hid.add_characteristic(
        GattCharacteristic(
            bus,
            "/org/crandesk/gatt/hid/map",
            "2a4b",
            ["encrypt-read"],
            hid,
            HID_REPORT_DESC_BYTES,
        )
    )
    hid.add_characteristic(
        GattCharacteristic(
            bus,
            "/org/crandesk/gatt/hid/ctrl",
            "2a4c",
            ["write-without-response"],
            hid,
            bytes([0x00]),
        )
    )
    hid.add_characteristic(
        GattCharacteristic(
            bus,
            "/org/crandesk/gatt/hid/proto",
            "2a4e",
            ["read", "write-without-response"],
            hid,
            bytes([0x01]),  # Report Protocol
        )
    )

    report_chrcs = {}
    for report_id, default_len in [(1, 8), (2, 5), (3, 2)]:
        c = GattCharacteristic(
            bus,
            f"/org/crandesk/gatt/hid/rep{report_id}",
            "2a4d",
            ["encrypt-read", "notify"],
            hid,
            bytes(default_len),
        )
        c.add_descriptor(
            GattDescriptor(
                bus,
                f"/org/crandesk/gatt/hid/rep{report_id}/ref",
                "2908",
                ["read"],
                c,
                bytes([report_id, 0x01]),  # Report ID, Input Report
            )
        )
        hid.add_characteristic(c)
        report_chrcs[report_id] = c

    app.add_service(hid)

    gatt_mgr = dbus.Interface(bus.get_object(BLUEZ_SERVICE, adapter_path), GATT_MANAGER_IFACE)
    adv_mgr = dbus.Interface(bus.get_object(BLUEZ_SERVICE, adapter_path), LE_ADV_MANAGER_IFACE)
    adv = HidAdvertisement(bus, local_name=alias)

    def on_reg_ok(label):
        def _cb():
            sys.stderr.write(f"[crandesk-bt-hid-bluez] {label} registered\n")
            sys.stderr.flush()
        return _cb

    def on_reg_err(label):
        def _cb(err):
            sys.stderr.write(f"[crandesk-bt-hid-bluez] {label} FAILED: {err}\n")
            sys.stderr.flush()
        return _cb

    gatt_mgr.RegisterApplication(
        app.path,
        {},
        reply_handler=on_reg_ok("BLE HID GATT"),
        error_handler=on_reg_err("BLE HID GATT"),
    )
    adv_mgr.RegisterAdvertisement(
        adv.get_path(),
        {},
        reply_handler=on_reg_ok("BLE Advertisement"),
        error_handler=on_reg_err("BLE Advertisement"),
    )

    def stdin_loop():
        stdin = sys.stdin.buffer
        while True:
            hdr = stdin.read(1)
            if not hdr:
                break
            n = hdr[0]
            frame = stdin.read(n)
            if len(frame) != n:
                break
            # Frame format from `crandesk-bt-hid`: [0xA1, report_id, ...payload]
            if len(frame) >= 3 and frame[0] == 0xA1:
                rid = frame[1]
                payload = frame[2:]
                chrc = report_chrcs.get(rid)
                if chrc is not None:
                    GLib.idle_add(chrc.notify_bytes, payload)

    threading.Thread(target=stdin_loop, daemon=True).start()
    sys.stderr.write(
        f"[crandesk-bt-hid-bluez] BLE HOGP ready on {adapter_path} — pair '{alias}' in iPhone Settings -> Bluetooth\n"
    )
    sys.stderr.flush()
    GLib.MainLoop().run()


# ---------------------------------------------------------------------------
# Mode 2: Classic BR/EDR HID SDP Profile (`--classic`)
# ---------------------------------------------------------------------------

SDP_XML = f"""<?xml version="1.0" encoding="UTF-8" ?>
<record>
  <attribute id="0x0001"><sequence><uuid value="0x1124"/></sequence></attribute>
  <attribute id="0x0004"><sequence>
    <sequence><uuid value="0x0100"/><uint16 value="0x0011"/></sequence>
    <sequence><uuid value="0x0011"/></sequence>
  </sequence></attribute>
  <attribute id="0x0005"><sequence><uuid value="0x1002"/></sequence></attribute>
  <attribute id="0x0006"><sequence>
    <uint16 value="0x656e"/><uint16 value="0x006a"/><uint16 value="0x0100"/>
  </sequence></attribute>
  <attribute id="0x0009"><sequence><sequence>
    <uuid value="0x1124"/><uint16 value="0x0100"/>
  </sequence></sequence></attribute>
  <attribute id="0x000d"><sequence><sequence>
    <sequence><uuid value="0x0100"/><uint16 value="0x0013"/></sequence>
    <sequence><uuid value="0x0011"/></sequence>
  </sequence></sequence></attribute>
  <attribute id="0x0100"><text value="CranDesk HID"/></attribute>
  <attribute id="0x0101"><text value="CranDesk Bluetooth Mouse and Keyboard"/></attribute>
  <attribute id="0x0102"><text value="CranDesk"/></attribute>
  <attribute id="0x0201"><uint16 value="0x0111"/></attribute>
  <attribute id="0x0202"><uint8 value="0xC0"/></attribute>
  <attribute id="0x0203"><uint8 value="0x21"/></attribute>
  <attribute id="0x0204"><boolean value="true"/></attribute>
  <attribute id="0x0205"><boolean value="true"/></attribute>
  <attribute id="0x0206"><sequence><sequence>
    <uint8 value="0x22"/><text encoding="hex" value="{HID_REPORT_DESC_HEX}"/>
  </sequence></sequence></attribute>
  <attribute id="0x0207"><sequence><sequence>
    <uint16 value="0x0409"/><uint16 value="0x0100"/>
  </sequence></sequence></attribute>
  <attribute id="0x020b"><uint16 value="0x0100"/></attribute>
  <attribute id="0x020c"><uint16 value="0x0c80"/></attribute>
  <attribute id="0x020d"><boolean value="false"/></attribute>
  <attribute id="0x020e"><boolean value="true"/></attribute>
</record>
"""


class HidProfile(dbus.service.Object):
    @dbus.service.method("org.bluez.Profile1", in_signature="", out_signature="")
    def Release(self):
        pass


def run_classic(alias="CranDesk HID"):
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus()
    adapter_path = find_adapter(bus)
    configure_adapter(bus, adapter_path, alias=alias, discoverable=True)
    _agent = register_agent(bus)
    mgr = dbus.Interface(bus.get_object(BLUEZ_SERVICE, "/org/bluez"), "org.bluez.ProfileManager1")
    HidProfile(bus, "/org/crandesk/hid_profile")
    mgr.RegisterProfile(
        "/org/crandesk/hid_profile",
        HID_UUID,
        {
            "Role": "server",
            "RequireAuthentication": False,
            "RequireAuthorization": False,
            "ServiceRecord": SDP_XML,
        },
    )

    sc = socket.socket(socket.AF_BLUETOOTH, socket.SOCK_SEQPACKET, socket.BTPROTO_L2CAP)
    si = socket.socket(socket.AF_BLUETOOTH, socket.SOCK_SEQPACKET, socket.BTPROTO_L2CAP)
    sc.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    si.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sc.bind((socket.BDADDR_ANY, PSM_CTRL))
    si.bind((socket.BDADDR_ANY, PSM_INTR))
    sc.listen(1)
    si.listen(1)

    state = {"intr": None}
    lock = threading.Lock()

    def accept_loop():
        while True:
            try:
                c_ctrl, addr = sc.accept()
                c_intr, _ = si.accept()
                sys.stderr.write(f"[crandesk-bt-hid-bluez] Classic iOS HID connected: {addr}\n")
                sys.stderr.flush()
                with lock:
                    if state["intr"] is not None:
                        try:
                            state["intr"].close()
                        except Exception:
                            pass
                    state["intr"] = c_intr
                while True:
                    req = c_ctrl.recv(64)
                    if not req:
                        break
                    # Reply Handshake Successful (0x00) to SET_PROTOCOL / SET_IDLE / SET_REPORT.
                    if (req[0] & 0xF0) in (0x70, 0x90, 0x50):
                        try:
                            c_ctrl.send(b"\x00")
                        except Exception:
                            break
                c_ctrl.close()
            except Exception as exc:
                sys.stderr.write(f"[crandesk-bt-hid-bluez] accept err: {exc}\n")
                sys.stderr.flush()

    def stdin_loop():
        stdin = sys.stdin.buffer
        while True:
            hdr = stdin.read(1)
            if not hdr:
                break
            n = hdr[0]
            frame = stdin.read(n)
            if len(frame) != n:
                break
            with lock:
                conn = state["intr"]
            if conn is not None:
                try:
                    conn.send(frame)
                except Exception:
                    with lock:
                        if state["intr"] is conn:
                            state["intr"] = None

    threading.Thread(target=accept_loop, daemon=True).start()
    threading.Thread(target=stdin_loop, daemon=True).start()
    sys.stderr.write(f"[crandesk-bt-hid-bluez] Classic HID ready — pair '{alias}' in iPhone Bluetooth settings\n")
    sys.stderr.flush()
    GLib.MainLoop().run()


def main():
    p = argparse.ArgumentParser(description="BlueZ 5.x Bluetooth HID Device helper for CranDesk")
    p.add_argument("--classic", action="store_true", help="Use Classic BR/EDR SDP HID instead of BLE HOGP")
    p.add_argument("--name", default="CranDesk HID", help="Bluetooth device name shown in iOS Settings")
    args = p.parse_args()
    if args.classic:
        run_classic(alias=args.name)
    else:
        run_ble_hogp(alias=args.name)


if __name__ == "__main__":
    main()
