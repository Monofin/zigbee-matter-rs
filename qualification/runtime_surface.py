"""Retain descriptor metadata from the synthetic bench for comparison with the catalogue."""
import json
from pathlib import Path


async def verify(controllers, node, root, phase):
    from chip.clusters import Objects as C
    from chip.clusters.ClusterObjects import ALL_CLUSTERS

    async def discover(ctrl):
        desc=C.Descriptor
        root_ep=await ctrl.ReadAttribute(node,[(1,desc.Attributes.PartsList)])
        endpoints=sorted(set(root_ep[1][desc][desc.Attributes.PartsList]))
        output={}
        for ep in endpoints:
            if ep < 2: continue
            result=await ctrl.ReadAttribute(node,[(ep,desc.Attributes.ServerList)])
            clusters=list(result[ep][desc][desc.Attributes.ServerList])
            members={}
            paths=[]
            for cluster in clusters:
                cls=ALL_CLUSTERS.get(cluster)
                if cls is None: continue
                paths.extend([(ep,cls.Attributes.AttributeList),(ep,cls.Attributes.AcceptedCommandList)])
                if hasattr(cls.Attributes,"EventList"):
                    paths.append((ep,cls.Attributes.EventList))
            values=await ctrl.ReadAttribute(node,paths)
            for cluster in clusters:
                cls=ALL_CLUSTERS.get(cluster)
                if cls is None: continue
                attrs=cls.Attributes
                view=values[ep][cls]
                record={"attributes":sorted(view[attrs.AttributeList]),
                        "commands":sorted(view[attrs.AcceptedCommandList])}
                if hasattr(attrs,"EventList") and isinstance(view.get(attrs.EventList),list):
                    record["events"]=sorted(view[attrs.EventList])
                members[str(cluster)]=record
            output[str(ep)]=members
        return output

    first=await discover(controllers[0])
    assert first==await discover(controllers[1]),"different descriptor surfaces across fabrics"
    file=root / "runtime-surface.json"
    if phase=="restore":
        assert first==json.loads(file.read_text()),"descriptor surface changed after restart"
    else:
        file.write_text(json.dumps(first,indent=2,sort_keys=True)+"\n")
    print(f"PASS descriptor, attribute and accepted-command lists for {len(first)} synthetic endpoints agree across fabrics",flush=True)


def coverage(file, catalogue):
    surface=json.loads(file.read_text())
    index=json.loads(catalogue.read_text())["paths"]
    lookup={"attribute_id":"attributes","command_id":"commands","event_id":"events"}
    present=[]
    missing=[]
    for name,path in sorted(index.items()):
        field=next((key for key in lookup if key in path),None)
        if field not in ("attribute_id","command_id"): continue
        supported=any(path[field] in ep.get(str(path["cluster_id"]),{}).get(lookup[field],[]) for ep in surface.values())
        (present if supported else missing).append(name)
    return {"advertised":present,"absent":missing}


if __name__ == "__main__":
    import sys
    print(json.dumps(coverage(Path(sys.argv[1]),Path(__file__).with_name("matter-paths.json")),indent=2))
