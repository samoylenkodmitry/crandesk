#!/usr/bin/env python3
"""BlueZ 5.x Bluetooth HID Device helper for `crandesk-bt-hid`.

Registers a standard Bluetooth HID Combo Mouse + Keyboard + Consumer Control SDP profile
with BlueZ `org.bluez.ProfileManager1`, accepts HID Control (PSM 17) & HID Interrupt (PSM 19)
L2CAP connections from a paired iPhone/iPad (with AssistiveTouch enabled), and forwards
length-prefixed `0xA1 ...` HID Interrupt frames received on stdin at sub-10 ms latency.

Usage on a Linux host with BlueZ (e.g. desktop Linux, SBC, or CranOS Linux container):
  sudo systemctl start bluetooth
  sudo crandesk-bt-hid --bluez-helper scripts/crandesk-bt-hid-bluez.py
  # Then pair "CranDesk HID" once in iPhone Settings -> Bluetooth.
"""

import socket
import sys
import threading
import dbus
import dbus.service
import dbus.mainloop.glib
from gi.repository import GLib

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


def main():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus()
    mgr = dbus.Interface(bus.get_object("org.bluez", "/org/bluez"), "org.bluez.ProfileManager1")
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
                sys.stderr.write(f"[crandesk-bt-hid-bluez] iOS HID connected: {addr}\n")
                sys.stderr.flush()
                with lock:
                    if state["intr"] is not None:
                        try:
                            state["intr"].close()
                        except Exception:
                            pass
                    state["intr"] = c_intr
                # Keep control channel open while peer stays connected.
                while c_ctrl.recv(64):
                    pass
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
    sys.stderr.write("[crandesk-bt-hid-bluez] Ready — pair 'CranDesk HID' in iPhone Bluetooth settings\n")
    sys.stderr.flush()
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
