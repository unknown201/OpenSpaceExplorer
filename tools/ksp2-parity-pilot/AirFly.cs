using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using KSP.Game;
using KSP.Modules;
using KSP.Sim;
using KSP.Sim.impl;
using KSP.Sim.State;
using UnityEngine;

namespace OpenSpaceExplorer.Validation
{
    // "airfly <name>": a plane OSE's hangar built (craft-plane-<name>.json) flown in the air with SAS off, so OSE can
    // fly the same inputs from KSP2's state and compare how each plane answers its controls. The runway runs
    // ("jetfly") never get there: SAS porpoises the hangar planes back into the runway.
    //   spool  on Runway_1, brakes on, engines staged at full throttle, 10 s
    //   place  lifted 3 km straight up (surface teleport), then teleported onto an equatorial orbit whose apoapsis is `Altitude` up, moving `Speed` m/s east over the
    //          ground, then turned level with its nose along the velocity (heading east, wings level), no spin
    //   hold   SAS prograde (surface), full throttle, 4 s
    //   free   SAS off, hands off, 3 s
    //   pitch  pitch +0.5 for 1 s, then hands off 4 s
    //   roll   roll +0.5 for 1 s, then hands off 4 s
    //   yaw    yaw +0.5 for 1 s, then hands off 4 s
    // Logged every tick: airfly-trace.csv (phase, speed, altitude, attitude quaternion and spin in the body's
    // frame, surface velocity, gravity, inputs, thrust), airfly-forces.csv (every part's airflow forces) and
    // airfly-surfaces.csv (each control surface's deflection). Only inputs, staging, SAS and the teleport are
    // used; physics is never modified.
    public static class AirFly
    {
        static GameInstance G => GameManager.Instance?.Game;
        static readonly CultureInfo Inv = CultureInfo.InvariantCulture;

        public const double Altitude = 3000, Speed = 140, Mu = 3.5316e12, KerbinRadius = 600000;

        // the nose's angle above the horizontal velocity, degrees, in the plane of up and the velocity
        static double NoseAngle(VesselComponent v)
        {
            var frame = G.UniverseModel.inertialReferenceFrame.bodyMotionFrame;
            var q = frame.localFrame.ToLocalRotation(v.ControlTransform.Rotation);
            var nose = q * new Vector3d(0, 1, 0);
            var up = -Vector.Reframed(v.gravityForPos, frame.localFrame).vector.normalized;
            var sv = Vector.Reframed(v.SurfaceVelocity, frame.localFrame).vector;
            var h = (sv - up * Vector3d.Dot(sv, up)).normalized;
            return Math.Atan2(Vector3d.Dot(nose, up), Vector3d.Dot(nose, h)) * 180 / Math.PI;
        }

        // A teleport runs as a coroutine over several frames (from the ground it first clears the landed state and
        // loads the body; time is paused meanwhile): wait until SpaceSimulation says it is over, then a few ticks.
        static readonly System.Reflection.FieldInfo Teleporting = typeof(SpaceSimulation).GetField("_isTeleporting", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Instance);
        static IEnumerator WaitTeleport(Action<string> mark)
        {
            for (int i = 0; i < 5; i++) yield return null;
            float t = 0;
            while (Teleporting != null && (bool)Teleporting.GetValue(G.SpaceSimulation) && t < 30) { t += Time.unscaledDeltaTime; yield return null; }
            if (Teleporting == null) { mark("no _isTeleporting field: waiting 5 s"); yield return new WaitForSecondsRealtime(5f); }
            else if (t >= 30) mark("teleport still going after 30 s");
            for (int i = 0; i < 3; i++) yield return new WaitForFixedUpdate();
        }

        static readonly System.Reflection.MethodInfo Sync = typeof(SpaceSimulation).GetMethod("SyncAfterTeleport", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Static);

        // turn the vessel so its control transform's +Y (the nose) lies along the horizontal surface velocity and
        // its -Z (the top) points up, with no spin
        static void Align(VesselComponent v)
        {
            var frame = G.UniverseModel.inertialReferenceFrame.bodyMotionFrame.localFrame;
            var qc = frame.ToLocalRotation(v.ControlTransform.Rotation);
            var tf = v.SimulationObject.transform;
            var qv = frame.ToLocalRotation(tf.Rotation);
            var up = -Vector.Reframed(v.gravityForPos, frame).vector.normalized;
            var sv = Vector.Reframed(v.SurfaceVelocity, frame).vector;
            var h = (sv - up * Vector3d.Dot(sv, up)).normalized;
            var want = QuaternionD.LookRotation(-up, h);
            var turned = want * QuaternionD.Inverse(qc) * qv;
            var universe = G.UniverseModel;
            bool paused = universe.IsTimePaused;
            universe.SetTimePaused(true, false);
            tf.RotationDriver.UpdateRotation(new Rotation(frame, turned));
            tf.AngularMotionDriver.UpdateAngularVelocity(MathDP.AsAngularVelocity(tf.motionModel.relativeToMotion, new Vector(tf.coordinateSystem, Vector3d.zero)));
            Sync.Invoke(null, new object[] { G.ViewController, G.UniverseView.PhysicsSpace, v.mainBody.transform.celestialFrame });
            universe.SetTimePaused(paused, false);
        }

        static IEnumerator Place(VesselComponent vessel, double argPe, double inertialSpeed, Action<string> mark)
        {
            double r = KerbinRadius + Altitude;
            double a = 1.0 / (2.0 / r - inertialSpeed * inertialSpeed / Mu);
            double e = (r - a) / a;
            var state = new KeplerOrbitState
            {
                referenceBodyGuid = "Kerbin", semiMajorAxis = a, eccentricity = e, inclination = 0, longitudeOfAscendingNode = 0,
                argumentOfPeriapsis = argPe, meanAnomalyAtEpoch = Math.PI, epoch = G.UniverseModel.UniverseTime,
            };
            G.SpaceSimulation.TeleportSimObjectToOrbit(vessel.SimulationObject, state, true);
            yield return WaitTeleport(mark);
            var v = G.ViewController.GetActiveSimVessel();
            mark("placed argPe " + argPe.ToString("F2", Inv) + ": alt " + v.AltitudeFromSeaLevel.ToString("F0", Inv) + " terrain " + v.AltitudeFromTerrain.ToString("F0", Inv)
                + " srf " + v.SrfSpeedMagnitude.ToString("F1", Inv) + " vs " + v.VerticalSrfSpeed.ToString("F1", Inv) + " nose " + NoseAngle(v).ToString("F2", Inv)
                + " roll " + v.Roll_HorizonRelative.ToString("F2", Inv) + " heading " + v.Heading.ToString("F1", Inv));
        }

        // Every part's drag cubes as KSP2 holds them (the rendered cube a procedural part's mass and drag read),
        // with its rigidbody mass: once, when logging starts.
        static void LogCubes(VesselComponent v, string path)
        {
            if (v == null) return;
            string F(double x) => x.ToString("R", Inv);
            using (var w = new StreamWriter(path, false))
            {
                w.WriteLine("index,part,mass,cube,weight,a0,a1,a2,a3,a4,a5,d0,d1,d2,d3,d4,d5,p0,p1,p2,p3,p4,p5,cx,cy,cz,sx,sy,sz");
                int i = 0;
                foreach (var part in v.SimulationObject.PartOwner.Parts)
                {
                    if (part.TryGetModuleData<PartComponentModule_Drag, Data_Drag>(out var drag))
                        foreach (var cube in drag.cubes)
                        {
                            var row = new List<string> { i.ToString(Inv), part.Name, F(part.PhysicsMass), cube.Name, F(cube.Weight) };
                            for (int k = 0; k < 6; k++) row.Add(F(cube.Area[k]));
                            for (int k = 0; k < 6; k++) row.Add(F(cube.Drag[k]));
                            for (int k = 0; k < 6; k++) row.Add(F(cube.Depth[k]));
                            row.Add(F(cube.Center.x)); row.Add(F(cube.Center.y)); row.Add(F(cube.Center.z));
                            row.Add(F(cube.Size.x)); row.Add(F(cube.Size.y)); row.Add(F(cube.Size.z));
                            w.WriteLine(string.Join(",", row));
                        }
                    i++;
                }
            }
        }

        // Every airflow force this tick in Unity world space (the part rigidbody's transform applied to KSP2's
        // relative force and point), with each rigidbody's mass and world centre of mass, and the craft's centre of
        // mass, nose and top in world space: enough to sum the torque about the craft's centre of mass.
        static void LogWorld(VesselComponent v, StreamWriter w, float t)
        {
            string F(double x) => x.ToString("R", Inv);
            var bodies = new List<(int, string, Rigidbody, PartBehavior)>();
            Vector3 com = Vector3.zero;
            float mass = 0;
            int i = 0;
            foreach (var part in v.SimulationObject.PartOwner.Parts)
            {
                if (G.SpaceSimulation.TryGetViewObject(part.SimulationObject, out var view))
                {
                    var pb = view.GetComponent<PartBehavior>();
                    var body = pb?.Rigidbody?.activeRigidBody;
                    if (body != null) { bodies.Add((i, part.Name, body, pb)); com += body.worldCenterOfMass * body.mass; mass += body.mass; }
                }
                i++;
            }
            if (mass <= 0) return;
            com /= mass;
            Transform ctl = null;
            if (G.SpaceSimulation.TryGetViewObject(v.SimulationObject, out var vv)) ctl = vv.transform;
            var nose = ctl != null ? ctl.up : Vector3.zero;
            var top = ctl != null ? -ctl.forward : Vector3.zero;
            foreach (var (index, name, body, pb) in bodies)
            {
                var rb = pb.Rigidbody.Model;
                if (rb == null) continue;
                var tr = body.transform;
                foreach (var list in new[] { rb.Forces, rb.SingleFrameForces })
                    foreach (var f in list)
                    {
                        var fo = tr.TransformDirection(f.RelativeForce);
                        var po = tr.TransformPoint(f.RelativePosition);
                        var c = body.worldCenterOfMass;
                        w.WriteLine(string.Join(",", new[] { t.ToString("F3", Inv), name, index.ToString(Inv), f.GetType().Name,
                            F(fo.x), F(fo.y), F(fo.z), F(po.x), F(po.y), F(po.z), F(body.mass), F(c.x), F(c.y), F(c.z),
                            F(com.x), F(com.y), F(com.z), F(nose.x), F(nose.y), F(nose.z), F(top.x), F(top.y), F(top.z) }));
                    }
            }
        }

        public static IEnumerator Run(MonoBehaviour host, VesselComponent vessel, string dir, Action<string> mark)
        {
            var input = G.ViewController.flightInputHandler;
            string phase = "spool";
            bool logging = false;
            IEnumerator Log()
            {
                using (var w = new StreamWriter(Path.Combine(dir, "out", "airfly-trace.csv"), false))
                using (var fw = new StreamWriter(Path.Combine(dir, "out", "airfly-forces.csv"), false))
                using (var dw = new StreamWriter(Path.Combine(dir, "out", "airfly-surfaces.csv"), false))
                using (var ww = new StreamWriter(Path.Combine(dir, "out", "airfly-world.csv"), false))
                {
                    LogCubes(G.ViewController.GetActiveSimVessel(), Path.Combine(dir, "out", "airfly-cubes.csv"));
                    ww.WriteLine("t,part,index,kind,fx,fy,fz,px,py,pz,mass,comx,comy,comz,vcx,vcy,vcz,nx,ny,nz,ux,uy,uz");
                    ReentryOrbit.forcesHeader = false;
                    dw.WriteLine("t,part,index,deflection_deg");
                    var deflection = typeof(Module_ControlSurface).GetField("_deflection", System.Reflection.BindingFlags.NonPublic | System.Reflection.BindingFlags.Instance);
                    w.WriteLine("t,phase,srf_speed,vspeed,alt_m,alt_terrain_m,pitch_deg,roll_deg,heading_deg,nose_deg,mass_t,qx,qy,qz,qw,wx,wy,wz,vx,vy,vz,gx,gy,gz,sas,in_pitch,in_roll,in_yaw,throttle,final_thrust_kn,mach,density,situation,ut");
                    double start = G.UniverseModel.UniverseTime, last = double.NegativeInfinity;
                    while (logging)
                    {
                        yield return new WaitForFixedUpdate();
                        var v = G.ViewController.GetActiveSimVessel();
                        if (v == null) continue;
                        double ut = G.UniverseModel.UniverseTime;
                        if (ut <= last) continue;
                        last = ut;
                        double thrust = 0;
                        foreach (var part in v.SimulationObject.PartOwner.Parts)
                            if (part.TryGetModuleData<PartComponentModule_Engine, Data_Engine>(out var de)) thrust += de.FinalThrustValue;
                        string F(double x) => x.ToString("R", Inv);
                        var c = v.flightCtrlState;
                        float tt = (float)(ut - start);
                        ReentryOrbit.LogForces(v, fw, tt);
                        LogWorld(v, ww, tt);
                        var frame = G.UniverseModel.inertialReferenceFrame.bodyMotionFrame;
                        var q = frame.localFrame.ToLocalRotation(v.ControlTransform.Rotation);
                        var wv = Vector.Reframed(frame.ToRelativeAngularVelocity(v.AngularVelocityMassAvg), frame.localFrame).vector;
                        var sv = Vector.Reframed(v.SurfaceVelocity, frame.localFrame).vector;
                        var gv = Vector.Reframed(v.gravityForPos, frame.localFrame).vector;
                        int pi = 0;
                        foreach (var part in v.SimulationObject.PartOwner.Parts)
                        {
                            if (G.SpaceSimulation.TryGetViewObject(part.SimulationObject, out var view))
                            {
                                var cs = view.GetComponent<Module_ControlSurface>();
                                if (cs != null)
                                    dw.WriteLine(string.Join(",", new[] { tt.ToString("F3", Inv), part.Name, pi.ToString(Inv), F((float)deflection.GetValue(cs)) }));
                            }
                            pi++;
                        }
                        w.WriteLine(string.Join(",", new[] {
                            F(ut - start), phase, F(v.SrfSpeedMagnitude), F(v.VerticalSrfSpeed), F(v.AltitudeFromSeaLevel), F(v.AltitudeFromTerrain),
                            F(v.Pitch_HorizonRelative), F(v.Roll_HorizonRelative), F(v.Heading), F(NoseAngle(v)), F(v.totalMass),
                            F(q.x), F(q.y), F(q.z), F(q.w), F(wv.x), F(wv.y), F(wv.z), F(sv.x), F(sv.y), F(sv.z), F(gv.x), F(gv.y), F(gv.z),
                            v.Autopilot != null && v.Autopilot.Enabled ? "1" : "0", F(c.pitch), F(c.roll), F(c.yaw), F(c.mainThrottle),
                            F(thrust), F(v.MachNumber), F(v.AtmDensity), v.Situation.ToString(), F(ut) }));
                    }
                }
            }
            void Phase(string name) { phase = name; mark("airfly " + name); }

            // spool up on the runway
            Phase("spool");
            SetGroup(KSPActionGroup.Brakes, true);
            input.OverrideInputMaxThrottle(true);
            vessel.ActivateNextStage();
            yield return new WaitForSeconds(10f);

            // the ground's own eastward speed here, scaled to the new height
            double rNow = KerbinRadius + vessel.AltitudeFromSeaLevel;
            double rot = vessel.OrbitalSpeed * (KerbinRadius + Altitude) / rNow;
            double speed = rot + Speed;
            mark("ground speed of rotation here " + vessel.OrbitalSpeed.ToString("F2", Inv) + ", inertial speed at apoapsis " + speed.ToString("F2", Inv));
            Phase("place");
            // off the runway first: up to the test height where it stands, then onto the orbit from the air
            SetGroup(KSPActionGroup.Brakes, false);
            var lift = new SurfaceTeleportState { ReferenceBodyGuid = vessel.mainBody.Name, Altitude = Altitude, Latitude = vessel.Latitude, Longitude = vessel.Longitude, VerticalSpeed = 0 };
            G.SpaceSimulation.TeleportSimObjectToSurface(vessel.SimulationObject, lift);
            yield return WaitTeleport(mark);
            float waited = 0;
            while ((G.ViewController.GetActiveSimVessel()?.AltitudeFromSeaLevel ?? 0) < Altitude / 2 && waited < 10) { waited += Time.unscaledDeltaTime; yield return null; }
            vessel = G.ViewController.GetActiveSimVessel();
            mark("lifted: alt " + vessel.AltitudeFromSeaLevel.ToString("F0", Inv) + " situation " + vessel.Situation + " nose " + NoseAngle(vessel).ToString("F2", Inv));
            yield return Place(vessel, 0, speed, mark);
            vessel = G.ViewController.GetActiveSimVessel();
            // the teleport keeps whatever attitude the craft had: turn it level, nose along the velocity, as the
            // teleports themselves set a rotation (time paused, sim transform, then the physics synced to it)
            Align(vessel);
            for (int i = 0; i < 3; i++) yield return new WaitForFixedUpdate();
            vessel = G.ViewController.GetActiveSimVessel();
            mark("aligned: alt " + vessel.AltitudeFromSeaLevel.ToString("F0", Inv) + " srf " + vessel.SrfSpeedMagnitude.ToString("F1", Inv) + " nose " + NoseAngle(vessel).ToString("F2", Inv)
                + " pitch " + vessel.Pitch_HorizonRelative.ToString("F2", Inv) + " roll " + vessel.Roll_HorizonRelative.ToString("F2", Inv) + " heading " + vessel.Heading.ToString("F1", Inv));
            if (G.ViewController.TryGetActiveVehicle(out var vehicle)) vehicle.SetSpeedDisplayMode(SpeedDisplayMode.Surface);
            vessel.SetAutopilotEnableDisable(true);
            vessel.SetAutopilotMode(AutopilotMode.Prograde);
            logging = true;
            var logger = host.StartCoroutine(Log());
            Phase("hold");
            yield return new WaitForSeconds(4f);

            Phase("free");
            vessel.SetAutopilotEnableDisable(false);
            yield return new WaitForSeconds(3f);
            foreach (var axis in new[] { "pitch", "roll", "yaw" })
            {
                Phase(axis);
                if (axis == "pitch") InputHolder.Pitch = 0.5f; else if (axis == "roll") InputHolder.Roll = 0.5f; else InputHolder.Yaw = 0.5f;
                yield return new WaitForSeconds(1f);
                InputHolder.Clear();
                yield return new WaitForSeconds(4f);
            }
            logging = false;
            yield return new WaitForFixedUpdate();
            yield return new WaitForFixedUpdate();
            host.StopCoroutine(logger);
        }

        static void SetGroup(KSPActionGroup group, bool on)
        {
            if (G.ViewController.TryGetActiveVehicle(out var v)) v.ControllableActionGroups?.SetGroup(group, on);
        }
    }
}
