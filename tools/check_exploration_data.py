"""Compare OSE exploration definitions with independently extracted, local KSP2 JSON.

No reference assets are distributed. Pass --reference to assets/ksp2/data in a
checkout that has the original extraction. This checks authored data, not gameplay.
"""
import argparse
import hashlib
import json
import math
from pathlib import Path


def read(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


def compare(reference, own):
    checks, sources = [], {}
    for folder in ["science/scienceExperiment", "science/science_region", "technodedata",
                   "explorationmissions", "missioncontrol"]:
        if not any((reference / folder).glob("*.json")):
            raise ValueError(f"Missing or empty reference extraction: {folder}")

    def source(path):
        sources[str(path.relative_to(reference))] = hashlib.sha256(path.read_bytes()).hexdigest()
        return read(path)

    def check(category, key, field, expected, actual):
        matches = expected == actual
        if isinstance(expected, float) and isinstance(actual, (float, int)):
            matches = math.isclose(expected, actual, rel_tol=1e-14, abs_tol=1e-12)
        checks.append(dict(category=category, key=key, field=field, ksp2=expected,
                           ose=actual, matches=matches))

    science = read(own / "science/index.json")
    reference_experiments, reference_bodies = {}, {}
    exp = {x["id"]: x for x in science["experiments"]}
    for path in sorted((reference / "science/scienceExperiment").glob("*.json")):
        raw = source(path)["data"]
        key = raw["ExperimentID"]
        reference_experiments[key] = raw
        actual = exp.get(key, {})
        for original, imported in [("DisplayName", "display_name_key"), ("DataValue", "data_value"),
                                   ("SampleValue", "sample_value"), ("TransmissionSize", "transmission_size"),
                                   ("RequiresEVA", "requires_eva")]:
            check("experiments", key, original, raw.get(original, False), actual.get(imported))
        kind = {"DataType": "Data", "SampleType": "Sample"}.get(raw["ExperimentType"], raw["ExperimentType"])
        check("experiments", key, "ExperimentType", kind, actual.get("kind"))
        expected = [dict(body=x.get("BodyName", ""), situation=x.get("ScienceSituation") or None,
                         region=x.get("ScienceRegion", ""), requires_region=x.get("RequiresRegion", False))
                    for x in raw["ValidLocations"]]
        check("experiments", key, "ValidLocations", expected, actual.get("valid"))

    bodies = {x["body"]: x for x in science["bodies"]}
    situation_fields = dict(HighOrbitMaxAltitude="high_orbit_max_m", LowOrbitMaxAltutude="low_orbit_max_m",
                            AtmosphereMaxAltutude="atmosphere_max_m", CelestialBodyScalar="body_scalar",
                            HighOrbitScalar="high_orbit_scalar", LowOrbitScalar="low_orbit_scalar",
                            AtmosphereScalar="atmosphere_scalar", SplashedScalar="splashed_scalar",
                            LandedScalar="landed_scalar")
    for path in sorted((reference / "science/science_region").glob("*.json")):
        raw = source(path)
        if "SituationData" not in raw:
            continue
        key = raw["BodyName"]
        reference_bodies[key] = raw
        actual = bodies.get(key, {})
        for original, imported in situation_fields.items():
            check("bodies", key, original, raw["SituationData"][original], actual.get("situations", {}).get(imported))
        regions = {x["id"]: x for x in actual.get("regions", [])}
        for region in raw["Regions"]:
            for original, imported in [("MapId", "map_id"), ("LandedScalar", "landed_scalar"),
                                       ("SplashedScalar", "splashed_scalar"), ("AtmosphereScalar", "atmosphere_scalar")]:
                value = region[original]
                if original == "MapId":
                    value %= 256
                check("regions", f'{key}/{region["Id"]}', original, value, regions.get(region["Id"], {}).get(imported))

    tech = {x["id"]: x for x in read(own / "tech-tree.json")}
    seen_tech = set()
    for path in sorted((reference / "technodedata").glob("*.json")):
        raw = source(path)
        key = raw["ID"]
        seen_tech.add(key)
        for original, imported in [("RequiredSciencePoints", "required_science"), ("UnlockedPartsIDs", "parts"),
                                   ("RequiredTechNodeIDs", "requires"), ("HiddenByNodeID", "hidden_by"),
                                   ("TierToUnlock", "tier")]:
            default = 0 if original == "TierToUnlock" else None
            check("technology", key, original, raw.get(original, default), tech.get(key, {}).get(imported))

    missions = {x["id"]: x for x in read(own / "missions.json")}
    seen_missions = set()
    for folder in ["explorationmissions", "missioncontrol"]:
        for path in sorted((reference / folder).glob("*.json")):
            raw = source(path)
            if not isinstance(raw, dict) or "missionStages" not in raw:
                continue
            key = raw["ID"]
            if key not in missions:
                continue  # tutorial-only definitions are not OSE mission entries
            seen_missions.add(key)
            actual = missions[key]
            check("missions", key, "active_at_start", raw.get("state") == "Active", actual["active_at_start"])
            check("missions", key, "stage_order", [s["StageID"] for s in raw["missionStages"]],
                  [s["id"] for s in actual["stages"]])
            for stage, imported in zip(raw["missionStages"], actual["stages"]):
                reward = sum(r.get("RewardAmount", 0) for r in stage.get("MissionReward", {}).get("MissionRewardDefinitions", [])
                             if r.get("MissionRewardType") == "SciencePoints")
                check("mission_rewards", f'{key}/{stage["StageID"]}', "science", reward, imported["science_reward"])
            activations = []

            def visit(value):
                if isinstance(value, dict):
                    if "ActivateMissionAction" in value.get("$type", ""):
                        activations.append(value["TargetMissionID"])
                    for child in value.values():
                        visit(child)
                elif isinstance(value, list):
                    for child in value:
                        visit(child)

            visit(raw)
            check("mission_chain", key, "activates", sorted(set(activations)), sorted(actual["activates"]))

    for category, expected, seen in [("experiments", set(exp), set(reference_experiments)),
                                     ("bodies", set(bodies), set(reference_bodies)),
                                     ("technology", set(tech), seen_tech),
                                     ("missions", set(missions), seen_missions)]:
        if expected - seen:
            raise ValueError(f"Missing reference {category}: {sorted(expected - seen)}")
    # Independent arithmetic from the reference definitions, for the journey ledger.
    mun = reference_bodies["Mun"]
    values = {}
    for region in mun["Regions"]:
        scalar = mun["SituationData"]["CelestialBodyScalar"] * mun["SituationData"]["LandedScalar"] * region["LandedScalar"]
        values[region["Id"]] = {name: {"data": reference_experiments[name]["DataValue"] * scalar,
                                               "sample": reference_experiments[name]["SampleValue"] * scalar}
                                    for name in ["CrewObservation", "SurfaceSurvey", "EnvironmentSurvey"]}
    return dict(kind="authored-data-comparison", checks=checks, source_sha256=sources,
                matched=sum(x["matches"] for x in checks), total=len(checks), mun_landed_values=values,
                limitations=["No new native KSP2 gameplay capture.", "Biome map downsampling and runtime behavior are separate checks.",
                             "Mission condition trees and part module tuning are not covered by this definition comparison."])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--reference", required=True, type=Path)
    parser.add_argument("--own", type=Path, default=Path("assets/own"))
    parser.add_argument("--out", required=True, type=Path)
    args = parser.parse_args()
    result = compare(args.reference, args.own)
    if not result["total"] or not result["source_sha256"]:
        parser.error("Reference extraction is empty")
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(result, indent=2), encoding="utf-8")
    print(f'{result["matched"]}/{result["total"]} authored-data fields match')
    for item in result["checks"]:
        if not item["matches"]:
            print(json.dumps(item, ensure_ascii=True))
    return int(result["matched"] != result["total"])


if __name__ == "__main__":
    raise SystemExit(main())
