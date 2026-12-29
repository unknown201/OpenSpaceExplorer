"""Every part's solid colliders, from the installed part prefabs, as the points of their convex hulls.

KSP2 parts touch the ground and each other on their prefabs' own colliders, not on their render meshes: convex
MeshColliders (`col_custom_engine`, `col_cylinder`, ...) and primitive Box/Sphere/Capsule colliders. Triggers
(ladders, airlocks, audio volumes), disabled colliders (a rover or gear tyre's `col_cylinder_16`: the wheel rolls
on its WheelCollider ray instead) and WheelColliders are not solid and are left out, as are colliders under an
inactive GameObject. The strike captures (`reference\\ksp2-strike-*\\colliders.csv`, `collider-points.csv`) list the
same colliders, live.

Each part's points (every enabled solid collider's vertices, or its primitive's outline) are written in the
part's own Unity frame, metres, to the millimetre, into `assets/own/collision-hulls.json` (`{part id: [[x, y, z],
...]}`), replacing the render-mesh hull `tools/export_collision_hulls.py` wrote for any part that has colliders;
parts without any keep that hull, as do parts whose colliders leave their authored bounds (deployables, whose
prefabs hold their colliders deployed). Like that exporter, each part keeps only its points farthest along 162 directions,
whose hull is within a few percent of the whole's. Procedural parts collide on the colliders baked with their shape and are left
out here.

    python tools/export_part_colliders.py --data D:/Projects/OpenSpaceExplorer/assets/ksp2/data/parts
"""
from __future__ import annotations

import argparse
import json
import math
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from export_collision_hulls import directions  # noqa: E402
from export_menu_scene import inverse, load_scene, mul  # noqa: E402
from export_web_assets import DEFAULT_INSTALL, Exporter, ROOT  # noqa: E402

SOLID = ("MeshCollider", "BoxCollider", "SphereCollider", "CapsuleCollider")


def apply(m, p):
    return [sum(m[i][k] * p[k] for k in range(3)) + m[i][3] for i in range(3)]


def sphere_points(c, r, n=3):
    """Points on a sphere: the 6 axis ends and 8 diagonal ends, enough for a hull within a few percent."""
    out = []
    for d in [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, -1, 0), (0, 0, 1), (0, 0, -1)]:
        out.append([c[i] + r * d[i] for i in range(3)])
    k = r / math.sqrt(3)
    for sx in (-1, 1):
        for sy in (-1, 1):
            for sz in (-1, 1):
                out.append([c[0] + sx * k, c[1] + sy * k, c[2] + sz * k])
    return out


def ring(c, r, axis, n=12):
    """A circle of radius `r` about `c` across `axis` (0 x, 1 y, 2 z)."""
    u, v = (axis + 1) % 3, (axis + 2) % 3
    out = []
    for i in range(n):
        a = 2 * math.pi * i / n
        p = list(c)
        p[u] += r * math.cos(a)
        p[v] += r * math.sin(a)
        out.append(p)
    return out


def primitive_points(kind, col):
    """A primitive collider's outline in its transform's own frame."""
    c = [col.m_Center.x, col.m_Center.y, col.m_Center.z]
    if kind == "BoxCollider":
        s = [col.m_Size.x / 2, col.m_Size.y / 2, col.m_Size.z / 2]
        return [[c[0] + a * s[0], c[1] + b * s[1], c[2] + d * s[2]] for a in (-1, 1) for b in (-1, 1) for d in (-1, 1)]
    if kind == "SphereCollider":
        return sphere_points(c, col.m_Radius)
    # CapsuleCollider: a cylinder of the radius between two half-spheres, `m_Height` end to end
    axis = col.m_Direction
    half = max(col.m_Height / 2 - col.m_Radius, 0.0)
    out = []
    for sign in (-1, 1):
        e = list(c)
        e[axis] += sign * half
        out += ring(e, col.m_Radius, axis)
        tip = list(e)
        tip[axis] += sign * col.m_Radius
        out.append(tip)
        mid = list(e)
        mid[axis] += sign * col.m_Radius / math.sqrt(2)
        out += ring(mid, col.m_Radius / math.sqrt(2), axis, 8)
    return out


def mesh_points(mesh):
    from UnityPy.helpers.MeshHelper import MeshHandler

    h = MeshHandler(mesh)
    h.process()
    return [list(tuple(v)[:3]) for v in h.m_Vertices]


def named_values(data, key):
    """Every value of `key` anywhere in a part's data."""
    if isinstance(data, dict):
        for k, v in data.items():
            if k == key and isinstance(v, str):
                yield v
            else:
                yield from named_values(v, key)
    elif isinstance(data, list):
        for v in data:
            yield from named_values(v, key)


def support(points, dirs):
    """The points farthest along each direction: a subset of the hull's vertices whose hull is close to the whole's."""
    kept = []
    for d in dirs:
        best = max(points, key=lambda p: p[0] * d[0] + p[1] * d[1] + p[2] * d[2])
        if best not in kept:
            kept.append(best)
    return kept


def colliders(root, skip=()):
    """(node name, kind, points in the root's frame) of every enabled solid collider under active GameObjects.

    Colliders named in `skip` are left out: a wheel's `suspensionColliderName` (its tyre, `col_cylinder_16`),
    which Module_WheelSuspension turns off once the part is in flight."""
    to_root = inverse(root.world)
    out = []

    def visit(n, active):
        active = active and n.active
        if active:
            for cc in n.components():
                kind = cc.type.name
                if kind not in SOLID or n.name in skip:
                    continue
                col = cc.read()
                if not getattr(col, "m_Enabled", True) or getattr(col, "m_IsTrigger", False):
                    continue
                if kind == "MeshCollider":
                    if not col.m_Mesh or not col.m_Mesh.path_id:
                        continue
                    pts = mesh_points(col.m_Mesh.read())
                else:
                    pts = primitive_points(kind, col)
                m = mul(to_root, n.world)
                out.append((n.name, kind, [apply(m, p) for p in pts]))
        for c in n.children:
            visit(c, active)

    visit(root, True)
    return out


def fits(points, bounds):
    """Whether a hull sits in a part's authored bounds (Unity part frame), within a quarter of their largest side.

    A deployable's prefab carries its colliders as deployed (an antenna's open dish, a scanner's boom, a launch
    clamp's tower): those would collide where the stowed part is not, so such parts keep their render hull, or
    their box (as `ose_sim::collide`'s `part_models_sit_in_their_authored_bounds` checks)."""
    c, size = bounds["center_m"], bounds["size_m"]
    c = [c["x"], c["y"], c["z"]] if isinstance(c, dict) else c
    size = [size["x"], size["y"], size["z"]] if isinstance(size, dict) else size
    big = max(size)
    for k in range(3):
        lo, hi = min(p[k] for p in points), max(p[k] for p in points)
        if abs(lo - (c[k] - size[k] / 2)) >= 0.25 * big or abs(hi - (c[k] + size[k] / 2)) >= 0.25 * big:
            return False
    return True


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--install", type=Path, default=Path(DEFAULT_INSTALL))
    parser.add_argument("--data", type=Path, default=ROOT / "assets/ksp2/data/parts")
    parser.add_argument("--out", type=Path, default=ROOT / "assets/own/collision-hulls.json")
    parser.add_argument("--catalog", type=Path, default=ROOT / "assets/own/parts-catalog.json")
    parser.add_argument("--only", nargs="*", help="part ids to export (default: every part)")
    parser.add_argument("--report", type=Path, help="also write each part's colliders here (JSON)")
    args = parser.parse_args()
    exporter = Exporter(args.install, ROOT / "target/part-colliders-export", 64, False)
    hulls = json.loads(args.out.read_text(encoding="utf-8")) if args.out.exists() else {}
    report = {}
    dirs = directions()
    bounds = {d["id"]: d.get("bounds") for d in json.loads(args.catalog.read_text(encoding="utf-8"))}
    replaced, kept, failed, deployed = 0, 0, [], []
    for path in sorted(args.data.glob("*.json")):
        pid = path.stem
        if args.only and pid not in args.only:
            continue
        if "procedural" in pid:
            continue
        skip = set(named_values(json.loads(path.read_text(encoding="utf-8")), "suspensionColliderName"))
        try:
            env, _ = exporter.env_for_key(pid + ".prefab")
            roots = [root for sf in env.assets for root in load_scene(sf) if root.name == pid]
            found = [colliders(root, skip) for root in roots]
            found = [f for f in found if f]
        except Exception as e:  # noqa: BLE001 - a part whose prefab will not load keeps its render hull
            failed.append(f"{pid} ({e})")
            continue
        if not found:
            kept += 1
            continue
        # model-only roots share the prefab's name; the part prefab is the one with the most colliders
        cols = max(found, key=len)
        pts = support([[round(c, 3) for c in p] for _, _, ps in cols for p in ps], dirs)
        if bounds.get(pid) and not fits(pts, bounds[pid]):
            deployed.append(pid)
            continue
        hulls[pid] = pts
        report[pid] = [{"name": n, "kind": k, "points": len(ps)} for n, k, ps in cols]
        replaced += 1
        print(pid, [(n, k) for n, k, _ in cols], flush=True)
    args.out.write_text(json.dumps(hulls, separators=(",", ":"), sort_keys=True) + "\n", encoding="utf-8")
    if args.report:
        args.report.write_text(json.dumps(report, indent=1, sort_keys=True) + "\n", encoding="utf-8")
    print(f"{replaced} parts on their colliders, {kept} without colliders keep their render hull -> {args.out}")
    if deployed:
        print(f"{len(deployed)} whose colliders leave their bounds keep their render hull or box: " + ", ".join(deployed))
    if failed:
        print(f"{len(failed)} failed: " + ", ".join(failed), file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
