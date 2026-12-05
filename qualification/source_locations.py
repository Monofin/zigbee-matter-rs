"""Recover individual operation locations from the exact files used to build the inventory."""
from collections import Counter
import hashlib
import json


def shape(node, parents, location):
    yield "expose", {**{k:v for k,v in node.items() if k not in ("features","item_type")}, "parents":parents}, location
    children=parents+[node.get("property") or node.get("name") or node["type"]]
    for i,child in enumerate(node.get("features",[])):
        yield from shape(child,children,f"{location}/features/{i}")
    if "item_type" in node:
        yield from shape(node["item_type"],children+["[]"],location+"/item_type")


def z2m(row):
    for i,node in enumerate(row["exposes"]):
        yield from shape(node,[],f"/exposes/{i}")
    for category in ("from_zigbee","to_zigbee","tuya_datapoints"):
        for i,entry in enumerate(row[category]):
            data=dict(entry)
            if category=="tuya_datapoints" or data["symbol"] is None:
                data["declaration"]=[row["path"],row["symbol"],i]
            yield ("tuya_datapoint" if category=="tuya_datapoints" else category),data,f"/{category}/{i}"
    for i,hook in enumerate(row["hooks"]):
        yield "hook",{"operation":hook,"declaration":[row["path"],row["symbol"]]},f"/hooks/{i}"
    if row["dynamic_exposes"]:
        yield "dynamic_exposes",{"declaration":[row["path"],row["symbol"]]},"/dynamic_exposes"
    if "turns_off_at_brightness_1" in row:
        yield "brightness_1_quirk",{"active":row["turns_off_at_brightness_1"]},"/turns_off_at_brightness_1"


def deconz(row):
    if row["match"].get("requires_review"):
        yield "match_predicate",{"path":row["path"],"match":row["match"].get("predicate")},"/match"
    for subdev,sub in enumerate(row["subdevices"]):
        for n,item in enumerate(sub["items"]):
            location=f"/subdevices/{subdev}/items/{n}"
            yield "resource",{"type":sub["type"],"name":item["name"]},location
            for key in ("read","write","parse"):
                if key in item:
                    yield key,{"item":item["name"],**item[key]},location+"/"+key
            if "static" in item:
                yield "static",{"item":item["name"],"value":item["static"]},location+"/static"


def locations(directory,inventory,listings,decisions):
    by_signature={(src,cat,json.dumps(d["signature"],sort_keys=True)):index for (src,cat,index),d in decisions.items()}
    counts=Counter()
    for lock in inventory["source_locks"]:
        source=lock["source"]
        raw=None
        if source!="zha":
            data=(directory/(source+".jsonl")).read_bytes()
            if hashlib.sha256(data).hexdigest()!=lock["jsonl_sha256"]:
                raise ValueError(f"{source} source listing checksum mismatch")
            raw=data.splitlines()
        for row in (r for r in listings if r["source"]==source):
            refs=row["requirement_indices"]
            index=row["source_row"]
            if source=="zha":
                # ZHA inventories already retain a source declaration (and builder
                # line when applicable); each membership occurs exactly once.
                ops=[(cat,i,decisions[source,cat,i]["signature"]["declaration"])
                     for cat,indices in refs.items() for i in indices]
            else:
                original=json.loads(raw[index-1])
                if any(original[k]!=row[k] for k in ("source","path","symbol")) or original["revision"]!=lock["revision"]:
                    raise ValueError(f"Source identity changed at {source}/{index}")
                walker=z2m if source=="z2m" else deconz
                ops=[(cat,by_signature[source,cat,json.dumps(sig,sort_keys=True)],at) for cat,sig,at in walker(original)]
            if {(cat,i) for cat,i,_ in ops}!={(cat,i) for cat,indices in refs.items() for i in indices}:
                raise ValueError(f"Function membership mismatch at {source}/{index}")
            for cat,i,_ in ops:
                counts[source,cat,i]+=1
            yield {"source":source,"source_row":index,"operations":ops}
    if counts!={k:v["source_uses"] for k,v in decisions.items()}:
        raise ValueError("Source occurrence counts differ from the pinned inventory")
