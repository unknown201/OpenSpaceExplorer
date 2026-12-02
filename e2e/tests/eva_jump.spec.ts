import { expect, Page, test } from "@playwright/test";
import { deleteTestCampaign } from "../helpers/campaign";

// A Kerbal on EVA on the pad: let go of the ladder, walk, stop and jump. KSP2 (trace run 14,
// reference/ksp2-run14-eva) keeps the Kerbal upright with the same heading all through a jump, and its animator
// takes off (JUMP_START) on the jump input. The client reports the Kerbal it draws on the flight HUD's
// `data-ose-kerbal` (`state=<animator state>;heading=<deg>;lean=<deg>`); without WebGPU nothing is drawn and the
// test is skipped.
type Pose = { state: string; heading: number; lean: number };

async function pose(page: Page): Promise<Pose | null> {
  const raw = await page.locator('[data-ose="flight"]').getAttribute("data-ose-kerbal");
  if (!raw) return null;
  const f = Object.fromEntries(raw.split(";").map(kv => kv.split("=")));
  return { state: f.state, heading: Number(f.heading), lean: Number(f.lean) };
}

/// The drawn Kerbal every frame for `ms`, sampled in the page (a round trip a frame misses short states on a
/// slow browser).
function sample(page: Page, ms: number): Promise<Pose[]> {
  return page
    .evaluate(ms => new Promise<string[]>(resolve => {
      const hud = document.querySelector('[data-ose="flight"]')!;
      const out: string[] = [];
      const until = performance.now() + ms;
      const tick = () => {
        const raw = hud.getAttribute("data-ose-kerbal");
        if (raw) out.push(raw);
        if (performance.now() < until) requestAnimationFrame(tick);
        else resolve(out);
      };
      requestAnimationFrame(tick);
    }), ms)
    .then(raws => raws.map(raw => {
      const f = Object.fromEntries(raw.split(";").map(kv => kv.split("=")));
      return { state: f.state, heading: Number(f.heading), lean: Number(f.lean) };
    }));
}

/// Smallest angle between two headings, degrees.
const apart = (a: number, b: number) => Math.abs(((a - b + 540) % 360) - 180);

test("a Kerbal jumps upright, keeps its heading and plays the take-off", async ({ page, baseURL }, testInfo) => {
  const errors: string[] = [];
  page.on("pageerror", error => errors.push(error.message));
  await page.goto(baseURL!);
  await page.locator('[data-ose="player-name"]').fill("jump pilot");
  await page.locator('[data-ose="login"]').click();
  await page.locator('[data-ose="play"]').click();
  await page.locator('[data-ose="session-join"]').first().waitFor();
  if (!(await page.locator("#create-name").isVisible())) {
    await page.locator("#create-details > summary").click();
  }
  await page.selectOption("#create-mode", "Sandbox");
  const campaign = `eva jump ${Date.now()}`;
  await page.fill("#create-name", campaign);
  await page.locator('[data-ose="create"]').click();
  try {
    await page.locator('[data-ose="ksc-vab"]').click();
    await page.locator('[data-ose="vab-clear"]').click();
    for (const part of ["Tin Can", "Mk16-XL"]) {
      await page.locator('[data-ose="vab-search"]').fill(part);
      await page.locator('[data-ose="vab-part"]').first().dblclick();
    }
    await page.locator('[data-ose="vab-name"]').fill("jump pod");
    await page.locator('[data-ose="vab-launch"]').click();
    await expect(page.locator('[data-ose="flight"].open')).toBeVisible();
    const hints = page.getByRole("button", { name: "No more hints" });
    if (await hints.isVisible()) await hints.click();
    await page.locator('[data-ose="flight-eva"]').click();
    await expect(page.locator("#fh-board")).toBeVisible();
    await page.waitForTimeout(1500);
    test.skip((await pose(page)) === null, "no WebGPU: the Kerbal is not drawn");

    // let go of the ladder and come down to the ground (the flag button shows once it stands there)
    await page.keyboard.press("Space");
    await expect(page.locator("#fh-flag")).toBeVisible({ timeout: 15_000 });
    await page.waitForTimeout(1500);
    // walk away from the pod a little, then stand
    await page.keyboard.down("s");
    await page.waitForTimeout(2000);
    await page.keyboard.up("s");
    await page.waitForTimeout(1500);
    const before = (await pose(page))!;
    expect(before.state).toBe("Idle");
    expect(before.lean).toBeLessThan(2);

    // jump, sampling the drawn Kerbal every frame until it has landed and settled
    const sampling = sample(page, 2500);
    await page.keyboard.press("Space");
    const samples = await sampling;
    await testInfo.attach("jump-poses", { body: JSON.stringify({ before, samples }, null, 1), contentType: "application/json" });
    const states = [...new Set(samples.map(s => s.state))];
    expect(states).toContain("JumpStart");
    expect(states).toContain("JumpEnd");
    for (const s of samples) {
      expect(s.lean, `upright in the jump (${s.state})`).toBeLessThan(2);
      expect(apart(s.heading, before.heading), `heading in the jump (${s.state})`).toBeLessThan(2);
    }

    // switching the jetpack on (R, the Kerbal's RCS) plays JP_OPEN and comes back to IDLES; KSP2 blocks
    // input while it switches (2 s)
    await page.waitForTimeout(1000);
    const opening = sample(page, 3000);
    await page.keyboard.press("r");
    const open = await opening;
    await testInfo.attach("jetpack-poses", { body: JSON.stringify(open, null, 1), contentType: "application/json" });
    const openStates = open.map(s => s.state);
    expect(openStates).toContain("JetpackOpen");
    expect(openStates[openStates.length - 1]).toBe("Idle");
    expect(errors).toEqual([]);
  } finally {
    // later tests join the first campaign in the list: leave none behind (also when skipped)
    await deleteTestCampaign(page, campaign);
  }
});
