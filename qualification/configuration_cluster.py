"""Native CHIP binding for the documented development configuration cluster.

The protocol contains semantic fields, not arbitrary JSON or Tuya DP numbers.
"""
from dataclasses import dataclass, make_dataclass
from typing import Union, List
from chip.clusters.ClusterObjects import (Cluster, ClusterAttributeDescriptor,
    ClusterCommand, ClusterObjectDescriptor, ClusterObjectFieldDescriptor)
from chip.clusters.Types import Nullable, NullValue
from chip.tlv import uint

ID=0xfff1fc00
NAMES=('TemperatureUnit','BatteryState','BatteryPercent','TargetDistance',
       'RadarSensitivity','MaximumRange','MinimumRange','FadingTime','DetectionDelay',
       'PowerOnBehavior','BacklightMode','Current','Voltage','Countdown','ChildLock',
       'Position','MotorSpeed')
class Configuration(Cluster):
    id=ID
    descriptor=ClusterObjectDescriptor(Fields=[])
    class Attributes: pass

ATTRS={}
for ident,name,typ in [(i,n,Union[Nullable,int]) for i,n in enumerate(NAMES)]+[
    (0xfff8,'GeneratedCommandList',List[uint]),(0xfff9,'AcceptedCommandList',List[uint]),
    (0xfffa,'EventList',List[uint]),(0xfffb,'AttributeList',List[uint]),
    (0xfffc,'FeatureMap',uint),(0xfffd,'ClusterRevision',uint)]:
    cls=make_dataclass(name,[('value',typ)],bases=(ClusterAttributeDescriptor,),namespace={
        'cluster_id':ID,'attribute_id':ident,'attribute_type':ClusterObjectFieldDescriptor(Type=typ)})
    setattr(Configuration.Attributes,name,cls)
    ATTRS[ident]=cls
    Configuration.descriptor.Fields.append(ClusterObjectFieldDescriptor(Label=name,Tag=ident,Type=typ))

@dataclass
class SetField(ClusterCommand):
    cluster_id=ID
    command_id=0
    is_client=True
    field:uint=0
    value:int=0
    descriptor=ClusterObjectDescriptor(Fields=[
        ClusterObjectFieldDescriptor(Label='field',Tag=0,Type=uint),
        ClusterObjectFieldDescriptor(Label='value',Tag=1,Type=int)])

def register():
    # The pinned native SDK builds these indexes once from its generated module
    # and provides no vendor-schema registration API. Keep this compatibility
    # hook in the bench client, never in the bridge or its device model.
    from chip.clusters import Attribute
    Attribute._ClusterIndex[ID]=Configuration
    for ident,attr in ATTRS.items():Attribute._AttributeIndex[ID,ident]=(attr,Configuration)
