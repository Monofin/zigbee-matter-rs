"""Address bridged endpoints by the numbers in the bridge's configuration.

The Matter node gives each bridged device an endpoint number of its own and
keeps it for as long as the device is configured. The configured
`matter_endpoint` names the device to the bridge and ends its UniqueID. The
fixtures know only the configured numbers, so these views of a controller
translate each way.

What the bridge does not know yet: an attribute that can be null is null. Most
Matter attributes cannot say "unknown", and for those the node serves the last
value the device gave, or the type's zero before the first. The fixtures state
that value where a device's answer is missing, invalid or unconfirmed.
"""
import asyncio
import copy

from chip.clusters import Objects as C

INFO = C.BridgedDeviceBasicInformation
PARTS = C.Descriptor.Attributes.PartsList
SUPPLIED = C.PowerSource.Attributes.EndpointList
KEYS = C.GroupKeyManagement
ROOT, AGGREGATOR = 0, 1


class _Subscription:
    def __init__(self, transaction, view):
        self._tx, self._view = transaction, view

    def __getattr__(self, name):
        return getattr(self._tx, name)

    def GetAttributes(self):
        return self._view.named(self._tx.GetAttributes())

    def GetAttribute(self, path):
        return self._tx.GetAttribute(getattr(path, "original", path))

    def SetAttributeUpdateCallback(self, callback):
        def update(path, _):
            named = copy.copy(path)
            object.__setattr__(named, "Path", self._view.path(path.Path))
            object.__setattr__(named, "original", path)
            callback(named, self)
        self._tx.SetAttributeUpdateCallback(update)

    def SetEventUpdateCallback(self, callback):
        self._tx.SetEventUpdateCallback(lambda event, _: callback(self._view.event(event), self))


class BridgedNode:
    """One controller's view of the bridge, by configured endpoint."""

    def __init__(self, controller):
        self._ctrl = controller
        self._number, self._name = {}, {}
        self._learning = asyncio.Lock()

    def __getattr__(self, name):
        return getattr(self._ctrl, name)

    async def _learn(self, node):
        found = await self._ctrl.ReadAttribute(node, [INFO.Attributes.UniqueID])
        self._number = {int(clusters[INFO][INFO.Attributes.UniqueID].rsplit("-", 1)[1], 16): number
                        for number, clusters in found.items() if INFO in clusters}
        self._name = {number: name for name, number in self._number.items()}

    async def number(self, node, name):
        """The node's endpoint number of configured endpoint `name`."""
        if name in (ROOT, AGGREGATOR):
            return name
        # Commands sent at once share one read of the whole node.
        async with self._learning:
            if name not in self._number:
                await self._learn(node)
        assert name in self._number, f"configured endpoint {name} is not served"
        return self._number[name]

    def name(self, number):
        return self._name.get(number, number)

    async def _paths(self, node, paths):
        out = []
        for path in paths or []:
            if isinstance(path, tuple) and isinstance(path[0], int):
                path = (await self.number(node, path[0]), *path[1:])
            elif isinstance(path, int) and not isinstance(path, bool):
                path = await self.number(node, path)
            elif getattr(path, "EndpointId", None) is not None:
                path = copy.copy(path)
                path.EndpointId = await self.number(node, path.EndpointId)
            elif not self._name:
                await self._learn(node)
            out.append(path)
        return out

    def path(self, path):
        path = copy.copy(path)
        object.__setattr__(path, "EndpointId", self.name(path.EndpointId))
        return path

    def event(self, event):
        event = copy.copy(event)
        event.Header = copy.copy(event.Header)
        event.Header.EndpointId = self.name(event.Header.EndpointId)
        return event

    def named(self, attributes):
        out = {}
        for number, clusters in attributes.items():
            if number in (ROOT, AGGREGATOR) and isinstance(clusters.get(C.Descriptor, {}).get(PARTS), list):
                descriptor = dict(clusters[C.Descriptor])
                descriptor[PARTS] = [self.name(part) for part in descriptor[PARTS]]
                clusters = {**clusters, C.Descriptor: descriptor}
            if isinstance(clusters.get(C.PowerSource, {}).get(SUPPLIED), list):
                source = dict(clusters[C.PowerSource])
                source[SUPPLIED] = [self.name(part) for part in source[SUPPLIED]]
                clusters = {**clusters, C.PowerSource: source}
            if isinstance(clusters.get(KEYS, {}).get(KEYS.Attributes.GroupTable), list):
                keys = dict(clusters[KEYS])
                groups = keys[KEYS.Attributes.GroupTable] = copy.deepcopy(keys[KEYS.Attributes.GroupTable])
                for group in groups:
                    group.endpoints = [self.name(part) for part in group.endpoints]
                clusters = {**clusters, KEYS: keys}
            out[self.name(number)] = clusters
        return out

    async def ReadAttribute(self, node, attributes, *args, **kwargs):
        result = await self._ctrl.ReadAttribute(node, await self._paths(node, attributes), *args, **kwargs)
        return self.named(result) if isinstance(result, dict) else _Subscription(result, self)

    async def ReadEvent(self, node, events, *args, **kwargs):
        result = await self._ctrl.ReadEvent(node, await self._paths(node, events), *args, **kwargs)
        return [self.event(e) for e in result] if isinstance(result, list) else _Subscription(result, self)

    async def WriteAttribute(self, node, attributes, *args, **kwargs):
        result = await self._ctrl.WriteAttribute(node, await self._paths(node, attributes), *args, **kwargs)
        for status in result or []:
            status.Path = self.path(status.Path)
        return result

    async def SendCommand(self, node, endpoint, *args, **kwargs):
        return await self._ctrl.SendCommand(node, await self.number(node, endpoint), *args, **kwargs)
