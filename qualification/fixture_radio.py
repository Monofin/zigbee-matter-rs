"""Synthetic peer responses for the isolated EZSP serial fixture."""
import json
import math
import time


def incoming(short, endpoint, cluster, zcl, destination=1, profile=0x0104):
    header = bytearray(19)
    header[1:7] = profile.to_bytes(2, "little") + cluster.to_bytes(2, "little") + bytes([endpoint, destination])
    header[14:16] = short.to_bytes(2, "little")
    header[18] = len(zcl)
    return bytes([0, 0x90, 1, 0x45, 0]) + header + zcl


class Peers:
    def __init__(self, directory):
        self.directory = directory
        self.values = {}
        self.identifying = {}
        self.fades = {}
        self.reject = None
        self.drop_reply = None
        # Routers that take a table question and never answer it.
        self.silent_tables = set()
        # Devices that take no frames: each comes back undelivered.
        self.asleep = set()
        # Binding rows by peer, as they stand on the wire.
        self.bindings = {}

    def attribute(self, short, ep, cluster, attr):
        if (short,cluster) in ((27,0x201),(28,0x202)):
            from climate_fixtures import attribute
            return attribute(self,short,ep,cluster,attr)
        if short==25 and cluster==0x300:
            from color_fixtures import attribute
            return attribute(self,short,ep,attr)
        if short==24 and cluster in (0x100,0x102):
            from combined_cover_fixtures import attribute
            return attribute(self,short,ep,cluster,attr)
        if short in (20,23,25,26) and cluster==6 and attr in (0,0x4000,0x4001,0x4002,0x4003):
            from lighting_fixtures import attribute
            return attribute(self,short,ep,attr)
        if cluster==8 and attr==0x4000:
            return self.values.get((short,ep,cluster,attr),(0x20,bytes([255])))
        if short in (40,41,42) and cluster in (0x0b04,0x0702):
            from meter_fixtures import radio_values
            return radio_values(self.directory,short,cluster,attr)
        key = (short, ep, cluster, attr)
        if short==62 and cluster==0x201:
            from thermostat_fixtures import read_value
            return read_value(self,key)
        if short in (60,61) and cluster == 0x202:
            return self.values.get(key, (0x30, bytes([0 if attr == 0 else short-60])))
        if cluster == 3 and attr == 0:
            remaining = max(0, int(self.identifying.get((short, ep), 0) - time.monotonic() + 0.999))
            return 0x21, remaining.to_bytes(2, "little")
        if cluster in (8,0x300):
            level_attr,remaining_attr=(0,1) if cluster==8 else (7,2)
            if attr in (level_attr,remaining_attr):
                position_key=(short,ep,cluster,level_attr)
                fade=self.fades.get(position_key)
                ticks=0
                if fade:
                    begin,end,start,target=fade
                    now=time.monotonic()
                    ticks=max(0,math.ceil((end-now)*10))
                    position=target if ticks==0 else round(start+(target-start)*(now-begin)/(end-begin))
                    self.values[position_key]=((0x20,bytes([position])) if cluster==8
                                               else (0x21,position.to_bytes(2,"little")))
                    # Deterministic device race: finish immediately after the
                    # first position read, before its separate timer read.
                    finish=self.directory/"finish-between-reads"
                    if attr==level_attr and ticks>0 and finish.exists() and finish.read_text().strip()==f"{short} {cluster}":
                        finish.unlink()
                        self.fades[position_key]=(begin,now,start,target)
                    if ticks==0:self.fades.pop(position_key)
                if attr==remaining_attr:return 0x21,ticks.to_bytes(2,"little")
        if cluster==0x300 and key not in self.values:
            if attr==0x400d:return 0x21,(153).to_bytes(2,"little")
            if attr in (7,0x4010):return 0x21,(250 if attr==7 else 0xffff).to_bytes(2,"little")
            if attr==15:return 0x18,bytes([0])
        defaults = {(8, 2): (0x20, 1), (8, 3): (0x20, 254), (6, 0): (0x10, 1), (8, 0): (0x20, 128), (8, 15): (0x18, 0),
                    (8, 17): (0x20, 255), (0x102, 8): (0x20, 50), (0x102, 7): (0x18, 9),
                    (0x102, 0x17): (0x18, 0), (0x100, 2): (0x18, 1)}
        if cluster == 0x102 and short in (21,22):
            if attr == (8 if short == 22 else 9):
                return None
            defaults[(0x102, 7)] = (0x18,17 if short == 22 else 9)
            defaults[(0x102, 9)] = (0x20,50)
        if key in self.values:
            return self.values[key]
        item = defaults.get((cluster, attr))
        return (item[0], bytes([item[1]])) if item else None

    def fade(self, short, ep, cluster, target, ticks):
        attr=0 if cluster==8 else 7
        key=short,ep,cluster,attr
        start=int.from_bytes(self.attribute(*key)[1],"little")
        self.fades.pop(key,None)
        if ticks:
            now=time.monotonic()
            self.fades[key]=(now,now+ticks/10,start,target)
        else:
            self.values[key]=(0x20,bytes([target])) if cluster==8 else (0x21,target.to_bytes(2,"little"))

    def accept(self, args):
        short = int.from_bytes(args[1:3], "little")
        cluster = int.from_bytes(args[5:7], "little")
        ep = args[8]
        payload = args[16:]
        assert args[15] == len(payload)
        if int.from_bytes(args[3:5], "little") == 0 and cluster == 0x0002:
            # Node_Desc_req: every fixture peer is a mains router whose
            # receiver stays on when idle (MAC capability 0x8e).
            descriptor = bytes([1, 0x40, 0x8e, 0x02, 0x10, 0x52, 0x80, 0, 0x2c, 0x80, 0, 0, 0])
            return [incoming(short, 0, 0x8002, bytes([payload[0], 0]) + payload[1:3] + descriptor, 0, 0)]
        if int.from_bytes(args[3:5], "little") == 0 and cluster in (0x0031, 0x0032):
            # Mgmt_Lqi_req and Mgmt_Rtg_req: delivered, then an empty table.
            with (self.directory / "tables.jsonl").open("a") as ledger:
                print(json.dumps(dict(short=short, cluster=cluster)), file=ledger)
            delivered = bytes([0, 0x90, 1, 0x3f, 0]) + args[:15] + bytes([0, 0])
            if short in self.silent_tables:
                return [delivered]
            return [delivered, incoming(short, 0, cluster | 0x8000, bytes([payload[0], 0, 0, payload[1], 0]), 0, 0)]
        if int.from_bytes(args[3:5], "little") == 0 and cluster in (0x0021, 0x0033):
            # Bind_req, and Mgmt_Bind_req answered one row to a page.
            with (self.directory / "bindings.jsonl").open("a") as ledger:
                print(json.dumps(dict(short=short, cluster=cluster, payload=payload[1:].hex())), file=ledger)
            delivered = bytes([0, 0x90, 1, 0x3f, 0]) + args[:15] + bytes([0, 0])
            rows = self.bindings.setdefault(short, [])
            if cluster == 0x0021:
                rows.append(bytes(payload[1:]))
                answer = bytes([payload[0], 0])
            else:
                page = rows[payload[1]:payload[1] + 1]
                answer = bytes([payload[0], 0, len(rows), payload[1], len(page)]) + b"".join(page)
            return [delivered, incoming(short, 0, cluster | 0x8000, answer, 0, 0)]
        control, seq, cmd = payload[:3]
        body = payload[3:]
        with (self.directory / "unicast.jsonl").open("a") as ledger:
            # The checks read this file as it grows, and a write over two pages
            # shows in two parts. So no line crosses a page: one that leaves too
            # little room for the next is padded to the end of its page.
            line = json.dumps(dict(short=short, endpoint=ep, cluster=cluster, zcl=payload.hex()))
            room = 4096 - (ledger.tell() + len(line) + 1) % 4096
            print(line + " " * (room if room < 1024 else 0), file=ledger)
        if short in self.asleep:
            return [bytes([0, 0x90, 1, 0x3f, 0]) + args[:15] + bytes([0x66, 0])]
        if short==30 and cluster==0x0b04 and control & 3==0 and cmd==0:
            from dc_meter_fixtures import read
            return read(self,short,ep,cluster,seq,body)
        if short==29 and cluster in (0x0b04,0x702) and control & 3==0 and cmd==0:
            from typed_meter_fixtures import read
            return read(self,short,ep,cluster,seq,body)
        # Peer-initiated services receive responses, never another default reply.
        if cluster == 0x19 and control & 8:
            return []
        if (cluster==10 and control & 3==0 and cmd in (1,4,11,13)) or (cluster==0xef00 and (control & 3==0 and cmd==11 or control & 3==1 and cmd in (0x24,0x25))):
            return []
        if cluster==0xef00 and control & 3==1 and cmd in (0,3):
            from tuya_fixtures import accept
            return accept(self,short,ep,seq,body,cmd)
        if self.reject == (short, cluster, cmd) and control & 3 == 1:
            self.reject = None
            return [incoming(short, ep, cluster, bytes([0x18, seq, 11, cmd, 1]))]
        if short==24 and cluster==0x102 and control & 3==1:
            from combined_cover_fixtures import command
            return command(self,short,ep,seq,cmd,body)
        reply = bytearray([0x18, seq])
        if control & 3 == 0 and cmd == 0:
            reply.append(1)
            for i in range(0, len(body), 2):
                attr = body[i:i + 2]
                reply.extend(attr)
                entry = self.attribute(short, ep, cluster, int.from_bytes(attr, "little"))
                refused = self.directory / "refuse-read"
                if refused.exists() and tuple(map(int, refused.read_text().split())) == (short, cluster, int.from_bytes(attr, "little")):
                    refused.unlink()
                    entry = None
                if entry is None:
                    reply.append(0x86)
                else:
                    ty, value = entry
                    reply.extend(bytes([0, ty]) + value)
        elif control & 3 == 0 and cmd == 2 and (short,cluster) in ((27,0x201),(28,0x202)):
            from climate_fixtures import write
            status=write(self,short,ep,cluster,int.from_bytes(body[:2],"little"),body[2],body[3:])
            reply.extend([4,status])
            if status: reply.extend(body[:2])
        elif control & 3 == 0 and cmd == 2:
            attr = int.from_bytes(body[:2], "little")
            if (cluster, attr) not in {(0x201, 0x12), (0x201, 0x1c), (0x202, 0), (8, 15), (8, 17), (8,0x4000), (6,0x4001),(6,0x4002),(6,0x4003), (0x300,15),(0x300,0x4010),(0x102, 0x17)}:
                reply.extend(bytes([4, 0x86]) + body[:2])
            else:
                self.values[short, ep, cluster, attr] = (body[2], body[3:])
                reply.extend([4, 0])
        elif control & 3 == 1:
            status = 0
            if cluster==0x201 and cmd==0 and short==27:
                from climate_fixtures import raise_lower
                raise_lower(self,short,ep,body)
            elif cluster==0x201 and cmd==0:
                from thermostat_fixtures import raise_lower
                raise_lower(self,short,ep,body)
            elif cluster == 3 and cmd == 0:
                self.identifying[short, ep] = time.monotonic() + int.from_bytes(body[:2], "little")
            elif cluster == 3 and cmd == 0x40:
                # Effects are independent of the commissioning IdentifyTime.
                status = 0 if len(body)==2 and body[0] in (0,1,2,11,254,255) and body[1]==0 else 0x85
            elif short in (20,23,25,26) and cluster==6 and cmd in (0,1,2,0x40,0x41,0x42):
                from lighting_fixtures import command
                command(self,short,ep,cmd,body)
            elif cluster == 6 and cmd <= 2:
                state = self.attribute(short, ep, 6, 0)[1][0]
                self.values[short, ep, 6, 0] = (0x10, bytes([cmd if cmd < 2 else 1 - state]))
            elif cluster == 8 and cmd <= 7:
                old=self.attribute(short,ep,8,0)[1][0]
                kind=cmd%4
                if kind==0:
                    target=max(1,body[0])
                    ticks=int.from_bytes(body[1:3],"little")
                    ticks=0 if ticks==0xffff else ticks
                elif kind==1:
                    target=254 if body[0]==0 else (1)
                    ticks=math.ceil(abs(target-old)*10/max(1,body[1]))
                elif kind==2:
                    target=min(254,max(1,old+(1 if body[0]==0 else -1)*body[1]))
                    ticks=int.from_bytes(body[2:4],"little")
                    ticks=0 if ticks==0xffff else ticks
                else:
                    target,ticks=old,0
                self.fade(short,ep,8,target,ticks)
                if cmd==4:
                    self.values[short,ep,6,0]=0x10,bytes([int(body[0]>0)])
            elif short==25 and cluster==0x300:
                from color_fixtures import command
                status=command(self,short,ep,cmd,body)
            elif cluster==0x300 and cmd in (10,0x47,0x4b,0x4c):
                val=int.from_bytes(self.attribute(short,ep,cluster,7)[1],"little")
                if cmd==10:
                    self.fade(short,ep,cluster,int.from_bytes(body[:2],"little"),int.from_bytes(body[2:4],"little"))
                elif cmd==0x4c:
                    step=int.from_bytes(body[1:3],"little")*(1 if body[0]==1 else -1)
                    target=max(int.from_bytes(body[5:7],"little"),min(int.from_bytes(body[7:9],"little"),val+step))
                    self.fade(short,ep,cluster,target,int.from_bytes(body[3:5],"little"))
                elif cmd==0x47 or body[0]==0:self.fade(short,ep,cluster,val,0)
                elif cmd==0x4b:
                    target=int.from_bytes(body[3:5] if body[0]==3 else body[5:7],"little")
                    rate=int.from_bytes(body[1:3],"little")
                    if rate:self.fade(short,ep,cluster,target,math.ceil(abs(target-val)*10/rate))
                    else:status=0x85
            elif cluster == 0x102 and short in (21,22) and cmd in (0, 1, 2, 8 if short == 22 else 5):
                if cmd != 2:
                    self.values[short, ep, cluster, 9 if short == 22 else 8] = (0x20, bytes([0 if cmd == 0 else 100 if cmd == 1 else body[0]]))
            else:
                status = 0x81
            if control & 0x10 and status == 0:
                return []
            reply.extend([11, cmd, status])
        else:
            raise ValueError(f"Unexpected fixture command {cluster:#x}/{cmd:#x}")
        if short == 20 and cluster == 8 and control & 3 == 0 and cmd == 0:
            trigger = self.directory / "interleave-level-read"
            if trigger.exists():
                on_attr, reported = map(int, trigger.read_text().split())
                if body == on_attr.to_bytes(2, "little"):
                    trigger.unlink()
                    # Inject before this read response. OnLevel is a different
                    # path and must survive either ordering of CurrentLevel.
                    report = bytes([0x18, 0xee, 10, 0, 0, 0x20, reported, 17, 0, 0x20, 121])
                    self.values[short, ep, 8, 17] = 0x20, bytes([121])
                    if on_attr == 1:
                        self.values[short, ep, 8, 0] = 0x20, bytes([reported])
                    return [incoming(short, ep, cluster, report), incoming(short, ep, cluster, reply)]
        if self.drop_reply == (short, cluster, cmd) and control & 3 == 1:
            self.drop_reply = None
            return []
        return [incoming(short, ep, cluster, reply)]
