import { test, expect } from '@playwright/test';
import { clickUntil } from './helpers';

// Storage (#storage, "Local by default."): the toggle switches the diagram and the table between
// SQLite (solo) and Postgres (team). Both states are laid out at once (one shown), so the scene
// never changes size: assertions read what is visible (innerText), not the DOM text.

test('storage toggle switches SQLite and PostgreSQL views, at one size', async ({ page }) => {
  await page.goto('/');
  const section = page.locator('#storage');
  await section.scrollIntoViewIfNeeded();
  await expect(section.locator('h2')).toHaveText('Local by default.');
  const h0 = await section.evaluate((el) => Math.round(el.getBoundingClientRect().height));

  const cmd = section.locator('[data-storage-cmd]');
  await expect(cmd).toHaveText(/graph\.db/, { useInnerText: true });

  const pgBtn = section.locator('button.seg').filter({ hasText: 'PostgreSQL' });
  await clickUntil(pgBtn, async () => /WICKED_STORE_URL=postgres:\/\/\S*\?schema=/.test(await cmd.innerText()));
  await expect(pgBtn).toHaveAttribute('data-on', 'true');
  await expect(pgBtn).toHaveAttribute('aria-pressed', 'true');
  const table = section.locator('.store-t');
  await expect(table).toContainText('the whole team, concurrently', { useInnerText: true });
  await expect(table).toContainText('serves the team graph; a local --db or WICKED_ESTATE_DB outranks it, with a warning', { useInnerText: true });
  // Memory and knowledge share the team Postgres too (estate#738, #740), but only when their own variables name it:
  // WICKED_STORE_URL selects the graph alone (crates/wicked-estate-mcp/src/main.rs, the domain store specs).
  await expect(table).toContainText('the MCP server serves them from the team Postgres when WICKED_MEMORY_DB and WICKED_KNOWLEDGE_DB name it', { useInnerText: true });
  await expect(section.locator('.sd-shared-db')).toHaveText(['graph', 'memory', 'knowledge']);
  await expect(section.locator('.sd')).toHaveAttribute('data-mode', 'team');
  await expect(section.locator('.sd-team')).toBeVisible();
  expect(await section.evaluate((el) => Math.round(el.getBoundingClientRect().height))).toBe(h0);

  await section.locator('button.seg').filter({ hasText: 'SQLite' }).click();
  await expect(cmd).toHaveText(/graph\.db/, { useInnerText: true });
  await expect(table).toContainText('one writer, no daemon', { useInnerText: true });
  await expect(section.locator('.sd-team')).toBeHidden();
});

// Criterion 6: no state moves a cylinder into its neighbour. The local stores fade where they stand in team mode, and
// the shared box shows the team picture (graph, memory, knowledge) as a dimmed outline in solo. 1024 and 320 are where
// the shared box is narrowest (its cylinders wrap there rather than overflow).
for (const vp of [{ width: 1440, height: 700 }, { width: 1280, height: 660 }, { width: 1920, height: 1080 }, { width: 1024, height: 700 }, { width: 390, height: 844 }, { width: 320, height: 700 }]) {
  test(`storage: the cylinders keep their places and a 10px gap in both modes at ${vp.width}x${vp.height}`, async ({ page }) => {
    await page.setViewportSize(vp);
    await page.goto('/');
    const section = page.locator('#storage');
    await section.scrollIntoViewIfNeeded();
    // tops are read against the section, so the click's own scroll (a phone's switch can sit under the sticky topbar,
    // and Playwright scrolls it clear) is not counted as a cylinder moving
    const boxes = () => section.locator('.sd-box--local .cyl').evaluateAll((els) => els.map((e) => {
      const r = e.getBoundingClientRect();
      const s = e.closest('#storage')!.getBoundingClientRect();
      return { l: Math.round(r.left), r: Math.round(r.right), t: Math.round(r.top - s.top) };
    }));
    const opacities = (sel: string) => section.locator(sel).evaluateAll((els) => els.map((e) => Number(getComputedStyle(e).opacity)));
    // every shared cylinder sits inside the shared box, and two on one row never touch
    const sharedFit = () => section.evaluate((el) => {
      const box = el.querySelector('.sd-box--shared')!.getBoundingClientRect();
      const cs = [...el.querySelectorAll('.sd-shared-db')].map((c) => c.getBoundingClientRect());
      const inside = cs.every((c) => c.left >= box.left && c.right <= box.right);
      const apart = cs.every((c, i) => i === 0 || cs[i - 1].top !== c.top || c.left - cs[i - 1].right >= 8);
      return { inside, apart };
    });
    const solo = await boxes();
    // solo shows the shared stores as a dimmed outline (read at load: no transition is running)
    expect(await opacities('.sd-shared-db')).toEqual([0.34, 0.34, 0.34]);
    expect(await opacities('.sd-box--local .cyl')).toEqual([1, 1, 1]);
    expect(await sharedFit()).toEqual({ inside: true, apart: true });
    const pgBtn = section.locator('button.seg').filter({ hasText: 'PostgreSQL' });
    await clickUntil(pgBtn, async () => (await section.locator('.sd').getAttribute('data-mode')) === 'team');
    // let the 0.3s fade finish
    await page.waitForTimeout(450);
    const team = await boxes();
    expect(team, 'a cylinder moved when switching to team').toEqual(solo);
    // polled: on a slow runner the 0.3s fade may still be running after the wait above
    await expect.poll(() => opacities('.sd-shared-db')).toEqual([1, 1, 1]);
    await expect.poll(() => opacities('.sd-box--local .cyl')).toEqual([0.22, 0.22, 0.22]);
    expect(await sharedFit()).toEqual({ inside: true, apart: true });
    for (const set of [solo, team]) {
      for (let i = 1; i < set.length; i++) expect(set[i].l - set[i - 1].r, 'labels closer than 10px').toBeGreaterThanOrEqual(10);
    }
  });
}
