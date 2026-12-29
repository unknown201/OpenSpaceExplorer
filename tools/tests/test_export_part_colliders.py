from pathlib import Path
from types import SimpleNamespace
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from export_menu_scene import mul, trs
from export_part_colliders import colliders, named_values, support


def vec(x, y, z):
    return SimpleNamespace(x=x, y=y, z=z)


def collider(kind, enabled=True, trigger=False, **fields):
    data = SimpleNamespace(m_Enabled=enabled, m_IsTrigger=trigger, **fields)
    return SimpleNamespace(type=SimpleNamespace(name=kind), read=lambda: data)


def node(name, comps=(), position=(0, 0, 0), scale=(1, 1, 1), active=True, parent=None):
    n = SimpleNamespace(name=name, active=active, children=[], world=trs(position, (0, 0, 0, 1), scale))
    n.components = lambda: iter(comps)
    if parent is not None:
        n.world = mul(parent.world, n.world)
        parent.children.append(n)
    return n


def box(size=(2, 2, 2), centre=(0, 0, 0), **kw):
    return collider("BoxCollider", m_Size=vec(*size), m_Center=vec(*centre), **kw)


class PartCollidersTest(unittest.TestCase):
    def test_only_enabled_solid_colliders_under_active_objects_count_in_the_parts_frame(self):
        root = node("part", position=(5, 0, 0))
        node("body", [box(), box(trigger=True, size=(9, 9, 9)), box(enabled=False, size=(8, 8, 8))],
             position=(0, 1, 0), scale=(2, 1, 1), parent=root)
        node("hidden", [box(size=(7, 7, 7))], active=False, parent=root)
        node("col_cylinder_16", [box(size=(6, 6, 6))], parent=root)
        found = colliders(root, {"col_cylinder_16"})
        self.assertEqual([(n, k) for n, k, _ in found], [("body", "BoxCollider")])
        pts = found[0][2]
        for axis, lo, hi in [(0, -2, 2), (1, 0, 2), (2, -1, 1)]:
            self.assertAlmostEqual(min(p[axis] for p in pts), lo)
            self.assertAlmostEqual(max(p[axis] for p in pts), hi)

    def test_a_capsule_reaches_its_full_height_along_its_axis(self):
        root = node("part", [collider("CapsuleCollider", m_Center=vec(0, 0, 0), m_Radius=0.5, m_Height=3.0,
                                      m_Direction=2)])
        pts = colliders(root)[0][2]
        self.assertAlmostEqual(max(p[2] for p in pts), 1.5)
        self.assertAlmostEqual(min(p[2] for p in pts), -1.5)
        self.assertAlmostEqual(max(p[0] for p in pts), 0.5)

    def test_the_suspension_collider_is_named_in_the_parts_data(self):
        data = {"modules": [{"data": {"suspensionColliderName": "col_cylinder_16", "x": [1]}}]}
        self.assertEqual(list(named_values(data, "suspensionColliderName")), ["col_cylinder_16"])

    def test_support_keeps_the_extremes(self):
        pts = [[0, 0, 0], [1, 0, 0], [-1, 0, 0], [0, 2, 0], [0, 0, -3]]
        kept = support(pts, [(1, 0, 0), (-1, 0, 0), (0, 1, 0), (0, 0, -1), (0.9, 0.1, 0)])
        self.assertEqual(sorted(map(tuple, kept)), [(-1, 0, 0), (0, 0, -3), (0, 2, 0), (1, 0, 0)])


if __name__ == "__main__":
    unittest.main()
