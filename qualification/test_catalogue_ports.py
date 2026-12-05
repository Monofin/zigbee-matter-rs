"""Evidence boundaries which are easy to break while extending the catalogue."""
import unittest
import json
from pathlib import Path

from catalogue_ports import listing_ports
from matter_mapping import align_expose_access, actions, ancillary, decide, expose, fingerprint_pairs


class MappingTests(unittest.TestCase):
    def test_a_parent_does_not_make_a_vendor_setting_a_level(self):
        s = {"type":"numeric","property":"brightness","parents":["light","effect"]}
        self.assertEqual(expose(s)["status"], "review")

    def test_command_and_state_are_distinct(self):
        s = {"type":"binary","property":"state_left","parents":["switch"],"endpoint":"left"}
        self.assertEqual(expose({**s,"access":1})["paths"], ["OnOff.onOff"])
        self.assertEqual(expose({**s,"access":2})["paths"], ["OnOff.On","OnOff.Off"])
        self.assertIn("OnOff.Toggle",expose({**s,"access":2,"value_toggle":"TOGGLE"})["paths"])
        self.assertNotIn("OnOff.Toggle",expose({**s,"access":1,"value_toggle":"TOGGLE"})["paths"])
        self.assertEqual(expose({"type":"enum","property":"state","parents":[]})["status"],"ambiguous")

    def test_keep_unknown_actions_and_direction(self):
        r=actions(["1_double","on_2","release"])
        self.assertEqual(r["status"],"partial")
        self.assertEqual(r["unresolved_values"],["release"])
        self.assertEqual(r["action_values"]["on_2"]["role"],"controller_intent")
        self.assertEqual(r["action_values"]["1_double"]["role"],"event")

    def test_reject_heat_as_smoke_and_generic_voc_index_as_concentration(self):
        self.assertFalse(decide("deconz","resource",{"type":"ZHAFire","name":"state/fire"},None).get("paths"))
        self.assertFalse(expose({"type":"numeric","property":"voc","unit":"VOC Index points"}).get("paths"))

    def test_source_write_without_a_writable_target(self):
        names=json.loads(Path(__file__).with_name("matter-paths.json").read_text())["paths"]
        for access,expected in ((2,"review"),(3,"partial")):
            sig={"type":"numeric","property":"pi_heating_demand","parents":["climate"],"access":access}
            decision=expose(sig)
            align_expose_access(decision,sig,names)
            self.assertEqual(decision["status"],expected)
            self.assertEqual(decision["unmapped_access"],["set"])
            self.assertEqual(decision["operations"],{} if access==2 else {"Thermostat.PIHeatingDemand":["observation"]})

    def test_cover_commands_do_not_invent_observed_position(self):
        names=json.loads(Path(__file__).with_name("matter-paths.json").read_text())["paths"]
        sig={"type":"enum","property":"state","parents":["cover"],"access":7,"values":["OPEN","CLOSE"]}
        decision=expose(sig)
        align_expose_access(decision,sig,names)
        self.assertEqual(decision["status"],"partial")
        self.assertEqual(decision["unmapped_access"],["observation"])
        self.assertNotIn("WindowCovering.StopMotion",decision["operations"])
        self.assertTrue(all(ops==["invoke"] for ops in decision["operations"].values()))

    def test_identify_effect_does_not_absorb_custom_animations(self):
        result=expose({"type":"enum","property":"effect","parents":[],"access":2,"values":["blink","candle"]})
        self.assertEqual(result["status"],"partial")
        self.assertEqual(result["mapped_values"],["blink"])
        self.assertEqual(result["unresolved_values"],["candle"])

    def test_heat_setpoint_needs_standard_wire_attribute_and_matching_item(self):
        s={"fn":"zcl:attr","item":"config/heatsetpoint","cl":"0x0201","at":"0x0012"}
        self.assertEqual(decide("deconz","write",s,None)["role"],"write")
        for extra in ({"mf":"0x1234"},{"at":"0x0011"},{"item":"config/offset"}):
            self.assertFalse(decide("deconz","write",{**s,**extra},None).get("paths"))

    def test_candidate_evidence_tiers(self):
        self.assertTrue(ancillary("Identify.TriggerEffect"))
        row=dict(source="z2m",source_row=1,path="test",symbol="A",manufacturers=[],models=[],
                 selectors=[{"endpoints":[{"ID":1,"profileID":260,"deviceID":12,"inputClusters":[3]}]}])
        inventory={"listings":[row],"device_types":[]}
        names={"Identify":{"cluster_id":3}}
        for paths,classification in [({"OnOff.onOff"},"family_only"),(set(),"ancillary_only")]:
            ev={("z2m",1):(row,{"from_zigbee":[0]},paths,{"family":1})}
            decisions={("z2m","from_zigbee",0):{"status":"family","matter_paths":dict.fromkeys(paths)}}
            out=list(listing_ports(inventory,ev,names,decisions))
            self.assertEqual(out[0]["mapping_disposition"],classification)

    def test_generic_models_do_not_create_pairs_by_product(self):
        row={"models":["TS0601","another"],"manufacturers":["A","B"],"selectors":[
            {"conditions":{"manufacturerName":"A","modelID":"TS0601"}},
            {"conditions":{"manufacturerName":"B","modelID":"another"}}]}
        self.assertEqual(set(fingerprint_pairs(row)),{("A","TS0601"),("B","another")})


if __name__ == "__main__":
    unittest.main()
