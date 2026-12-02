"""Build craft-gear.json for `strike gear`: the stock truck (craft-truck.json) with one of every landing gear,
landing leg and rover wheel part surface-attached on its roof, so one KSP2 run lists each part's PhysX rigidbody
(bodies.csv) for apply_measured_inertia.py.

    python tools/ksp2-parity-pilot/make_gear_craft.py <KSP2 part JSON folder>

The part folder holds KSP2's part definitions (assets/ksp2/data/parts on the reference machine); each added
part takes its module data from its definition.
"""
import json
import sys
import uuid
from pathlib import Path

HERE = Path(__file__).resolve().parent
PARTS = ['wheel_0v_rover', 'wheel_1v_rover', 'wheel_2v_rover_ruggedized', 'wheel_3v_rover',
         'landinggear_0v_steerable', 'landinggear_1v', 'landinggear_1v_fixed', 'landinggear_2v',
         'landinggear_3v', 'landinggear_4v', 'landingleg_0v', 'landingleg_1v', 'landingleg_2v', 'landingleg_3v']


def main():
    defs = Path(sys.argv[1])
    craft = json.loads((HERE / 'craft-truck.json').read_text(encoding='utf-8-sig'))
    assembly = craft['Assemblies'][0]['Assembly']
    root = assembly['parts'][0]
    template = next(p for p in assembly['parts'] if p['partState']['attachNodeStates'][0]['nodeId'] == 'srfAttach'
                    and p['partState']['attachNodeStates'][0]['AttachedPartGuid']['Guid'] == root['PartGuid']['Guid'])
    # a 3 x 5 grid on the roof, 2.2 m apart, the biggest parts at the ends
    spots = [(x, z) for z in (-4.4, -2.2, 0.0, 2.2, 4.4) for x in (-2.2, 0.0, 2.2)]
    for name, (x, z) in zip(PARTS, spots):
        data = json.loads((defs / f'{name}.json').read_text(encoding='utf-8-sig'))['data']
        part = json.loads(json.dumps(template))
        part['PartGuid'] = {'Guid': str(uuid.uuid5(uuid.NAMESPACE_URL, 'ose-gear-' + name)), 'DebugName': None}
        part['partName'] = name
        state = part['partState']
        state['localPosition'] = {'x': x, 'y': 2.0, 'z': z}
        state['localRotation'] = {'x': 0.0, 'y': 0.0, 'z': 0.0, 'w': 1.0}
        state['UserRotation'] = {'x': 0.0, 'y': 0.0, 'z': 0.0, 'w': 1.0}
        state['isMirrored'] = False
        state['resources'] = None
        part['PartModulesState'] = data['serializedPartModules']
        assembly['parts'].append(part)
    craft['Assemblies'][0]['Assembly']['AssemblyDefinition']['assemblyName'] = 'OSE gear inertia'
    craft["Metadata"]["Parts"] = len(assembly["parts"])
    (HERE / 'craft-gear.json').write_text(json.dumps(craft, indent=1), encoding='utf-8')
    print('craft-gear.json:', len(assembly['parts']), 'parts')


if __name__ == '__main__':
    main()
