// Headed browser acceptance fixture for the disposable built-in demo.
// Run with: node gui/web/tests/a11y-demo.mjs URL EVIDENCE_DIR
import assert from 'node:assert/strict';
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import { chromium } from 'playwright';

const url = process.argv[2] ?? 'http://127.0.0.1:8090/#demo';
const evidenceDir = process.argv[3] ?? '/tmp/the-2564';
mkdirSync(evidenceDir, { recursive: true });
const browser = await chromium.launch({ headless: false });
const page = await browser.newPage();

try {
  await page.goto(url);
  const tree = page.getByRole('tree', { name: 'Projects, worktrees and sessions' });
  await tree.waitFor({ state: 'attached', timeout: 60_000 });
  const project = page.getByRole('treeitem', { name: /^Project thegn,/ });
  const mainWorktree = project.getByRole('treeitem', { name: /^Worktree main,/ });
  const main = mainWorktree;
  const btop = page.getByRole('treeitem', { name: /^Session btop · top-a1b2,/ });
  const cargo = page.getByRole('treeitem', { name: /^Session cargo · build-7f3a,/ });
  await btop.waitFor({ state: 'attached', timeout: 60_000 });
  await cargo.waitFor({ state: 'attached', timeout: 60_000 });

  const initialSnapshot = await tree.ariaSnapshot();
  assert.match(initialSnapshot, /treeitem "Project thegn,/);
  assert.match(initialSnapshot, /treeitem "Session btop · top-a1b2,/);
  assert.match(initialSnapshot, /treeitem "Session cargo · build-7f3a,/);
  assert.equal(await main.evaluate(row => row.parentElement.closest('[role="treeitem"]')
    ?.getAttribute('aria-label')?.startsWith('Project thegn,')), true);
  assert.equal(await btop.evaluate(row => row.parentElement.closest('[role="treeitem"]')
    ?.getAttribute('aria-label')?.startsWith('Worktree main,')), true);
  assert.equal(await main.evaluate(row => row.parentElement.closest('[role="treeitem"]')
    ?.id), await project.getAttribute('id'));
  assert.equal(await btop.evaluate(row => row.parentElement.closest('[role="treeitem"]')
    ?.id), await mainWorktree.getAttribute('id'));
  const cargoWorktree = cargo.locator('xpath=ancestor::*[@role="treeitem"][1]');
  assert.match(await cargoWorktree.getAttribute('aria-label'), /^Worktree (tg\/)?merry-stream,/);
  assert.equal(await cargoWorktree.evaluate(row => row.parentElement.closest('[role="treeitem"]')
    ?.getAttribute('aria-label')?.startsWith('Project thegn,')), true);

  // Enter through the shipped page's sequential focus order. No fixture
  // controls are inserted around the accessibility mirror.
  let enteredTree = false;
  for (let i = 0; i < 8; i++) {
    await page.keyboard.press('Tab');
    if (await page.evaluate(() => document.activeElement?.getAttribute('role') === 'tree')) {
      enteredTree = true;
      break;
    }
  }
  assert.equal(enteredTree, true, 'Tab reaches the sidebar tree');
  await page.waitForFunction(() => document.querySelector('[role="treeitem"][aria-selected="true"]')
    ?.getAttribute('data-focused') === 'true', { timeout: 2_000 });
  assert.equal(await tree.getAttribute('tabindex'), '0');
  assert.equal(await tree.locator('[role="treeitem"][tabindex="0"]').count(), 0,
    'tree rows do not add sequential Tab stops');

  const selectedState = () => page.evaluate(() => {
    const tree = document.querySelector('[role="tree"]');
    const id = tree?.getAttribute('aria-activedescendant');
    const row = id && document.getElementById(id);
    return {
      focusIsTree: document.activeElement === tree,
      activeId: id,
      activeLabel: row?.getAttribute('aria-label'),
      activeSelected: row?.getAttribute('aria-selected') === 'true',
      activePaintedFocus: row?.getAttribute('data-focused') === 'true',
      selectedIds: [...(tree?.querySelectorAll('[role="treeitem"][aria-selected="true"]') ?? [])]
        .map(item => item.id),
    };
  });
  const assertFocusSelection = async () => {
    const state = await selectedState();
    assert.equal(state.focusIsTree, true, 'DOM focus stays on the tree container');
    assert.ok(state.activeId, 'tree exposes its selected row as active descendant');
    assert.equal(state.activeSelected, true, 'active descendant matches model selection');
    assert.deepEqual(state.selectedIds, [state.activeId], 'exactly one row is selected');
    return state;
  };

  // Enter and leave the tree with a selected row. Re-entry returns to the
  // same container and active descendant rather than a stale DOM row.
  const initialSelection = (await selectedState()).activeId;
  assert.equal((await selectedState()).activePaintedFocus, true,
    'sidebar focus is painted when Tab enters, before arrow navigation');
  await page.keyboard.press('ArrowDown');
  await page.waitForFunction(oldId => {
    const tree = document.querySelector('[role="tree"]');
    return tree?.getAttribute('aria-activedescendant') !== oldId;
  }, initialSelection, { timeout: 2_000 });
  let state = await assertFocusSelection();
  const selectedBeforeExit = state.activeId;
  await page.keyboard.press('Tab');
  await page.waitForFunction(() => !document.activeElement?.closest('[role="tree"]'));
  await page.waitForFunction(() => document.querySelector('[role="treeitem"][aria-selected="true"]')
    ?.getAttribute('data-focused') !== 'true', { timeout: 2_000 });
  assert.equal(await page.locator('[data-focused="true"]').count() > 0, true,
    'painted focus remains visible after leaving the sidebar');
  await page.keyboard.press('Shift+Tab');
  await page.waitForFunction(() => document.activeElement?.getAttribute('role') === 'tree');
  await page.waitForFunction(() => document.querySelector('[role="treeitem"][aria-selected="true"]')
    ?.getAttribute('data-focused') === 'true', { timeout: 2_000 });
  state = await assertFocusSelection();
  assert.equal(state.activeId, selectedBeforeExit, 'reverse Tab restores the existing selection');

  // Navigate by the app's actual row order, checking that each model update
  // and its aria-activedescendant agree. Arrows must not activate rows.
  const moveTo = async locator => {
    for (let i = 0; i < 40; i++) {
      if (await locator.evaluate(row => row.getAttribute('aria-selected') === 'true')) return;
      const prior = (await selectedState()).activeId;
      await page.keyboard.press('ArrowDown');
      await page.waitForFunction(oldId => {
        const tree = document.querySelector('[role="tree"]');
        return tree?.getAttribute('aria-activedescendant') !== oldId;
      }, prior, { timeout: 2_000 });
      await assertFocusSelection();
    }
    assert.fail('target row was not reachable in the sidebar');
  };
  const moveUpTo = async locator => {
    for (let i = 0; i < 40; i++) {
      if (await locator.evaluate(row => row.getAttribute('aria-selected') === 'true')) return;
      const prior = (await selectedState()).activeId;
      await page.keyboard.press('ArrowUp');
      await page.waitForFunction(oldId => document.querySelector('[role="tree"]')
        ?.getAttribute('aria-activedescendant') !== oldId, prior, { timeout: 2_000 });
      await assertFocusSelection();
    }
    assert.fail('target row was not reachable while moving up the sidebar');
  };

  await moveTo(project);
  assert.equal((await project.getAttribute('aria-expanded')), 'true');
  await moveTo(mainWorktree);
  await page.keyboard.press('ArrowRight');
  await page.waitForFunction(() => document.activeElement?.getAttribute('role') === 'button'
    && document.activeElement?.getAttribute('aria-label')?.startsWith('New session in'));
  assert.equal(await page.evaluate(() => document.activeElement?.getAttribute('aria-label')),
    'New session in main', 'the nested action has its visible computed name');
  assert.equal(await page.evaluate(() => document.activeElement?.closest('[role="treeitem"]')
    ?.getAttribute('aria-label')?.startsWith('Worktree main,')), true,
    'the nested action belongs to the selected main worktree');
  assert.equal(await page.locator('[role="treeitem"][aria-selected="true"][data-focused="true"]')
    .getAttribute('aria-label'), await mainWorktree.getAttribute('aria-label'),
  'canvas focus remains painted on the selected worktree');
  assert.equal(await page.evaluate(() => document.activeElement?.getAttribute('tabindex')), '-1',
    'the nested worktree action is keyboard reachable without another Tab stop');
  await page.keyboard.press('ArrowLeft');
  await page.waitForFunction(() => document.activeElement?.getAttribute('role') === 'tree');
  assert.equal(await mainWorktree.getAttribute('aria-selected'), 'true',
    'leaving the nested action preserves the main worktree selection');
  await moveUpTo(project);
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.querySelector('[role="treeitem"][aria-selected="true"]')
    ?.getAttribute('aria-expanded') === 'false');
  await assertFocusSelection();
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.querySelector('[role="treeitem"][aria-selected="true"]')
    ?.getAttribute('aria-expanded') === 'true');
  await assertFocusSelection();

  // Attach cargo, then move selection to btop while proving the active cargo
  // tab stays selected. This also covers keyboard activation from the tree.
  await moveTo(cargo);
  await page.keyboard.press('Enter');
  const cargoTab = page.getByRole('tab', { name: /cargo/i });
  await cargoTab.waitFor({ state: 'attached', timeout: 15_000 });
  await page.waitForFunction(() => document.querySelector('[role="tab"][aria-selected="true"]')
    ?.getAttribute('aria-label')?.toLowerCase().includes('cargo'));
  const cargoTabName = await cargoTab.getAttribute('aria-label');

  // The anchored btop row follows cargo in reverse navigation. The active
  // cargo tab stays selected until Enter activates the new row.
  await moveUpTo(btop);
  state = await assertFocusSelection();
  assert.match(state.activeLabel ?? '', /^Session btop · top-a1b2,/);
  assert.equal(await cargoTab.getAttribute('aria-selected'), 'true');

  // A known adjacent Down/Up pair changes only sidebar selection.
  await page.keyboard.press('ArrowDown');
  await page.waitForFunction(() => {
    const label = document.querySelector('[role="treeitem"][aria-selected="true"]')
      ?.getAttribute('aria-label') ?? '';
    return /^Worktree (tg\/)?merry-stream,/.test(label);
  });
  await assertFocusSelection();
  assert.equal(await cargoTab.getAttribute('aria-selected'), 'true');
  await page.keyboard.press('ArrowUp');
  await page.waitForFunction(() => document.querySelector('[role="treeitem"][aria-selected="true"]')
    ?.getAttribute('aria-label')?.startsWith('Session btop · top-a1b2,'));
  await assertFocusSelection();
  assert.equal(await cargoTab.getAttribute('aria-selected'), 'true');

  await page.keyboard.press('Tab');
  await page.waitForFunction(() => !document.activeElement?.closest('[role="tree"]'));
  await page.keyboard.press('Shift+Tab');
  await page.waitForFunction(() => document.activeElement?.getAttribute('role') === 'tree');
  state = await assertFocusSelection();
  assert.match(state.activeLabel ?? '', /^Session btop · top-a1b2,/,
    'reverse Tab restores the existing btop selection');
  assert.equal(await cargoTab.getAttribute('aria-selected'), 'true');
  await moveTo(btop);
  assert.equal(await cargoTab.getAttribute('aria-selected'), 'true');
  assert.equal(await project.getAttribute('aria-expanded'), 'true');
  await page.screenshot({ path: join(evidenceDir, 'before-attach.png') });

  // Keyboard attachment targets the active descendant. The nested click below
  // must invoke only the btop row action, leaving its project expanded.
  await page.keyboard.press('Enter');
  const btopTab = page.getByRole('tab', { name: /btop/i });
  await btopTab.waitFor({ state: 'attached', timeout: 15_000 });
  const output = page.getByRole('log', { name: /btop/i });
  await page.waitForFunction(() => {
    const selected = document.querySelector('[role="tab"][aria-selected="true"]');
    const output = document.querySelector('[role="log"][aria-label*="btop"]');
    return selected?.getAttribute('aria-label')?.toLowerCase().includes('btop')
      && Boolean(output?.textContent?.trim());
  }, null, { timeout: 15_000 });
  await page.waitForFunction(() => document.activeElement?.tagName === 'CANVAS'
    && document.querySelector('canvas')?.getAttribute('data-focused') === 'true',
  { timeout: 2_000 });
  assert.equal(await page.locator('[role="treeitem"][aria-selected="true"][data-focused="true"]')
    .count(), 0, 'sidebar painted focus clears when the attached session takes focus');
  assert.match(await output.textContent(), /btop|cpu|mem|load/i);
  assert.equal(await project.getAttribute('aria-expanded'), 'true');
  await page.screenshot({ path: join(evidenceDir, 'attached.png') });

  await page.keyboard.press('Tab');
  await page.waitForFunction(() => document.activeElement?.getAttribute('role') === 'tree');
  await moveTo(cargo);
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.querySelector('[role="tab"][aria-selected="true"]')
    ?.getAttribute('aria-label')?.toLowerCase().includes('cargo'));
  await btop.evaluate(row => row.dispatchEvent(new MouseEvent('click', { bubbles: true })));
  await page.waitForFunction(() => document.querySelector('[role="tab"][aria-selected="true"]')
    ?.getAttribute('aria-label')?.toLowerCase().includes('btop'));
  assert.equal(await project.getAttribute('aria-expanded'), 'true',
    'clicking the nested session does not also activate its project ancestor');
  assert.equal(await page.getByRole('tab', { selected: true }).getAttribute('aria-label'),
    await btopTab.getAttribute('aria-label'));

  console.log(JSON.stringify({
    browser: await browser.version(),
    url,
    treeSnapshot: initialSnapshot,
    activeCargoTabDuringSidebarMovement: cargoTabName,
    attachedTab: await btopTab.getAttribute('aria-label'),
    output: (await output.textContent()).trim().slice(0, 500),
    screenshots: [join(evidenceDir, 'before-attach.png'), join(evidenceDir, 'attached.png')],
  }, null, 2));
} finally {
  await browser.close();
}
