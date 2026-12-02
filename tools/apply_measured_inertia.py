"""Part inertia measured in KSP2 itself, for parts whose authored colliders give the wrong tensor.

The strike pilot's bodies.csv (GroundStrike.cs, `Bodies`) lists every part's PhysX rigidbody: mass, the inertia
tensor before RigidbodyBehavior's tensor scaling (`_unscaledInertiaTensor`) and its rotation, in the part's own
frame. For most parts that tensor is what export_flight_geometry.py computes from the prefab's colliders, but not
for wheels: the exporter counts colliders KSP2 does not use for the wheel's body, so the Inquisitive Rover's
wheel came out 6.5 times too large and the truck wheel 7 times (strike captures of 2026-12-02), and the other
gear, legs and rover wheels up to 3 times (`strike gear`, every such part on the truck's roof).

    python tools/apply_measured_inertia.py reference/ksp2-strike-rover-bodies/bodies.csv \
        reference/ksp2-strike-truck-bodies/bodies.csv --parts wheel_0v_rover wheel_2v_truck
    python tools/apply_measured_inertia.py reference/ksp2-strike-gear/bodies.csv --parts landinggear_0v_steerable ...

writes the per-tonne tensors to assets/own/measured-inertia.json and applies them to flight-geometry.json and
parts-catalog.json. export_flight_geometry.py applies measured-inertia.json after every export.
"""
import argparse
import csv
import json
from pathlib import Path
import numpy as np

ROOT = Path(__file__).resolve().parents[1]
MEASURED = ROOT / 'assets/own/measured-inertia.json'


def rotation(x, y, z, w):
    return np.array([[1 - 2 * (y * y + z * z), 2 * (x * y - z * w), 2 * (x * z + y * w)],
                     [2 * (x * y + z * w), 1 - 2 * (x * x + z * z), 2 * (y * z - x * w)],
                     [2 * (x * z - y * w), 2 * (y * z + x * w), 1 - 2 * (x * x + y * y)]])


def per_tonne(rows):
    """The mean per-tonne tensor, part frame (Unity axes), of every Full-physics row of one part."""
    tensors = []
    for r in rows:
        mass = float(r['mass'])
        if r['physics_mode'] != 'Full' or r['body_of'] or not mass > 0:
            continue
        R = rotation(*[float(r[k]) for k in ('irx', 'iry', 'irz', 'irw')])
        principal = np.array([float(r[k]) for k in ('ux', 'uy', 'uz')])
        if not np.isfinite(principal).all() or principal.min() <= 0:
            raise ValueError(f"{r['part']}: no unscaled tensor")
        tensors.append(R @ np.diag(principal) @ R.T / mass)
    if not tensors:
        raise ValueError('no rows')
    t = np.mean(tensors, axis=0)
    t = (t + t.T) / 2
    if np.linalg.eigvalsh(t).min() <= 0:
        raise ValueError('nonphysical measured inertia')
    return t


def apply(geometry, measured):
    """Overlay the measured tensors on {part id: flight geometry}."""
    for part, m in measured.items():
        if part in geometry:
            geometry[part]['inertia_per_t'] = m['inertia_per_t']
            geometry[part]['inertia_source'] = m['source']


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument('bodies', type=Path, nargs='+')
    p.add_argument('--parts', nargs='+', required=True)
    a = p.parse_args()
    measured = json.loads(MEASURED.read_text()) if MEASURED.exists() else {}
    for part in a.parts:
        for path in a.bodies:
            rows = [r for r in csv.DictReader(path.open(newline='')) if r['part'] == part]
            if rows:
                t = per_tonne(rows)
                measured[part] = {'inertia_per_t': [dict(zip('xyz', map(float, t[:, i]))) for i in range(3)],
                                  'source': 'ksp2_rigidbody: ' + path.parent.name}
                break
        else:
            raise SystemExit(f'{part}: not in any bodies.csv')
    MEASURED.write_text(json.dumps(measured, indent=2) + '\n')
    sidecar = ROOT / 'assets/own/flight-geometry.json'
    geometry = json.loads(sidecar.read_text(encoding='utf-8'))
    apply(geometry, measured)
    sidecar.write_text(json.dumps(geometry, separators=(',', ':')) + '\n', encoding='utf-8')
    catalog = ROOT / 'assets/own/parts-catalog.json'
    parts = json.loads(catalog.read_text(encoding='utf-8'))
    for part in parts:
        if part['id'] in measured:
            part['flight_geometry'] = geometry[part['id']]
    catalog.write_text(json.dumps(parts, separators=(',', ':')) + '\n', encoding='utf-8')
    print('Measured inertia:', ', '.join(sorted(measured)))


if __name__ == '__main__':
    main()
