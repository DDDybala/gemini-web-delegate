const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_bridge.js'), 'utf8');
const { hasVisibleApprovalCard, findApprovalCard, replyFingerprint, clickApproval, locateModelOptionPoint } = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);

class Element {
    constructor(tag, attrs, text, children) {
        this.tag = tag;
        this.attrs = attrs;
        this.innerText = text;
        this.children = children;
        this.clicked = 0;
        for (const child of children) child.parentElement = this;
    }

    click() {
        this.clicked += 1;
    }

    getBoundingClientRect() {
        return { left: 10, top: 10, width: 100, height: 32 };
    }

    getAttribute(name) {
        return this.attrs[name] ?? null;
    }

    matches(selectors) {
        return selectors.split(',').some(raw => {
            const selector = raw.trim().split(/\s+/).at(-1);
            const match = /^([\w-]+)?(?:\.([\w-]+))?(?:\[([\w-]+)(?:(\*?=)"([^"]*)")?\])?$/.exec(selector);
            if (!match) return false;
            const [, tag, cls, attr, op, value] = match;
            if (tag && this.tag !== tag) return false;
            if (cls && !this.attrs.class?.split(/\s+/).includes(cls)) return false;
            if (!attr) return true;
            const actual = this.getAttribute(attr);
            if (actual === null) return false;
            if (op === '=') return actual === value;
            if (op === '*=') return actual.includes(value);
            return true;
        });
    }

    closest(selectors) {
        if (this.matches(selectors)) return this;
        return this.parentElement?.closest(selectors) ?? null;
    }

    querySelectorAll(selectors) {
        return this.children.flatMap(child => [
            ...(child.matches(selectors) ? [child] : []),
            ...child.querySelectorAll(selectors),
        ]);
    }
}

const node = (tag, attrs = {}, text = '', ...children) => new Element(tag, attrs, text, children);
const button = text => node('button', {}, text);
const card = (...children) => node('div', { role: 'alertdialog' }, '', ...children);
const group = (...children) => node('div', { class: 'card-actions' }, '', ...children);
const wrap = child => node('div', {}, '', child);
const heading = text => node('h2', {}, text, node('span', {}, text));
const selectors = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]'];
const visible = el => el.getAttribute('class') !== 'invisible';
const inlineV2Card = (disabledAttrs = {}) => node(
    'remy-confirmation-card-v2',
    { class: 'collapsible draft-approval' },
    '',
    node(
        'gem-banner',
        { class: 'remy-confirmation-card-v2 variant-overlay' },
        '',
        node(
            'div',
            { class: 'button-row' },
            '',
            node(
                'div',
                { class: 'button-group' },
                '',
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, "Don't allow")),
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, 'Allow once')),
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, 'Always allow')),
            ),
        ),
    ),
);
const fixtures = [
    ['English waiting title in a visible card', true, card(heading('Waiting for your input'))],
    ['Straight apostrophe', true, wrap(group(button('Allow once'), button("Don't allow")))],
    ['Curly apostrophe', true, card(button('Allow'), button('Don’t allow'))],
    ['Deny and controls in separate wrappers within a card', true, card(wrap(button('Allow')), wrap(button('Deny')))],
    ['Shared action group', true, group(wrap(button('Allow once')), wrap(button('Deny')))],
    ['Simplified Chinese', true, card(button('仅允许这一次'), button('不允许'))],
    ['Traditional Chinese', true, card(button('允許這次'), button('拒絕'))],
    ['Localized waiting title', true, card(heading('等待您的輸入'))],
    ['Accessible labels and role buttons', true, group(
        node('div', { role: 'button', 'aria-label': 'Allow once' }),
        node('div', { role: 'button', 'aria-label': 'Don’t allow' }),
    )],
    ['Hidden card with visible descendants in the fixture', false, node('div', { role: 'dialog', hidden: '' }, '',
        heading('Waiting for your input'), button('Allow'), button('Deny'),
    )],
    ['Hidden waiting title', false, card(node('h2', { class: 'invisible' }, 'Waiting for your input'))],
    ['Assistant prose about a card', false, node('message-content', {}, '',
        card(heading('Waiting for your input'), button('Allow'), button('Deny')),
    )],
    ['Active inline remy-confirmation-card-v2 inside message-content', true, node('message-content', {}, '',
        inlineV2Card(),
    )],
    ['Expired disabled remy-confirmation-card-v2 inside message-content', false, node('message-content', {}, '',
        inlineV2Card({ disabled: 'true', 'aria-disabled': 'true' }),
    )],
    ['Expired aria-disabled controls inside card', false, card(
        heading('Waiting for your input'),
        node('button', { 'aria-disabled': 'true' }, 'Allow once'),
        node('button', { 'aria-disabled': 'true' }, "Don't allow"),
    )],
    ['Inline v2 card inside user-query ignored', false, node('user-query', {}, '',
        inlineV2Card(),
    )],
    ['Unrelated Allow-named control', false, node('button', { 'aria-label': 'Allow notifications' })],
    ['Allow and Deny in separate regions', false, node('main', {}, '', wrap(button('Allow')), wrap(button('Deny')))],
];

for (const [name, expected, region] of fixtures) {
    assert.equal(hasVisibleApprovalCard(node('body', {}, '', region), selectors, visible), expected, name);
}

const tail = 'x'.repeat(240);
const before = `earlier text 1${tail}`;
const after = `earlier text 2${tail}`;
assert.equal(before.length, after.length);
assert.equal(before.slice(-240), after.slice(-240));
assert.notEqual(replyFingerprint(before), replyFingerprint(after));
assert.equal(replyFingerprint(before), replyFingerprint(before));

// Verify findApprovalCard / clickSafeApprovalButton boundaries and priority
const strayAllow = node('button', { 'aria-label': 'Allow notifications' }, 'Allow notifications');
const strayRoot = node('body', {}, '', strayAllow);
assert.equal(findApprovalCard(strayRoot, selectors, visible), null, 'unrelated Allow button must not match approval card');

const onceBtn = button('Allow once');
const alwaysBtn = button('Always allow');
const denyBtn = button("Don't allow");
const activeCardRoot = node('body', {}, '', card(denyBtn, onceBtn, alwaysBtn));
const matchedCard = findApprovalCard(activeCardRoot, selectors, visible);
assert.ok(matchedCard, 'active card should be found');
assert.equal(matchedCard.allowButtons[0], alwaysBtn, 'Always allow must be prioritized over Allow once');

// Verify mixed CJK + ASCII tokenization in locateModelOptionPoint
const mixedOpt = node('button', { role: 'menuitemradio' }, '深度思考Pro');
const mixedDoc = node('body', {}, '', mixedOpt);
const mixedCtx = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        document: mixedDoc,
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);
assert.ok(mixedCtx.locateModelOptionPoint(['button'], ['深度思考', 'pro'], true), 'mixed CJK+ASCII option should match');
assert.equal(mixedOpt.clicked, 1);

// Verify promo modal auto-dismissal does not dismiss approval card
const promoBtn = button('Got it');
const promoDlg = node('div', { role: 'dialog' }, '', promoBtn);
const promoDoc = node('body', {}, '', promoDlg);
promoDoc.readyState = 'complete';
promoDoc.documentElement = { lang: 'en-US' };
promoDoc.querySelector = () => null;
const promoCtx = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        document: promoDoc,
        location: { href: 'https://gemini.google.com/app' },
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);
promoCtx.probe(false);
assert.equal(promoBtn.clicked, 1, 'non-blocking promo dialog should be auto-dismissed');

// Verify clickMention prefers exact app name over prefix-colliding sibling MCP apps (e.g. agy vs agy-laptop)
const laptopOpt = node('div', { role: 'option' }, 'agy-laptop\nCustom MCP App');
const desktopOpt = node('div', { role: 'option' }, 'agy\nCustom MCP App');
const mentionDoc = node('body', {}, '', laptopOpt, desktopOpt);
const mentionCtx = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        document: mentionDoc,
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);
assert.equal(mentionCtx.clickMention('agy'), true, 'exact mention match should succeed');
assert.equal(desktopOpt.clicked, 1, 'clickMention("agy") must click exact "agy" option, not "agy-laptop"');
assert.equal(laptopOpt.clicked, 0, 'clickMention("agy") must not click prefix-colliding "agy-laptop"');
assert.equal(mentionCtx.clickMention('agy-laptop'), true, 'longer sibling mention should also match');
assert.equal(laptopOpt.clicked, 1, 'clickMention("agy-laptop") must click "agy-laptop"');

const prefixedOptA = node('div', { role: 'option' }, '@agy-pc (Custom)');
const prefixedOptB = node('div', { role: 'option' }, '@agy (Custom)');
const mentionDoc2 = node('body', {}, '', prefixedOptA, prefixedOptB);
const mentionCtx2 = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        document: mentionDoc2,
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);
assert.equal(mentionCtx2.clickMention('agy'), true, 'first-token mention match should succeed');
assert.equal(prefixedOptB.clicked, 1, 'clickMention("agy") must prefer "@agy (Custom)" over "@agy-pc (Custom)"');
assert.equal(prefixedOptA.clicked, 0);

// Verify probe() ignores disabled or in-message Stop buttons so generating does not stick true
const inMsgStop = node('button', { 'aria-label': 'Stop reading' }, 'Stop');
const disabledStop = node('button', { 'aria-label': 'Stop response', 'aria-disabled': 'true' }, 'Stop');
const stopDoc = node('body', {}, '', node('message-content', {}, 'Done', inMsgStop), disabledStop);
stopDoc.readyState = 'complete';
stopDoc.documentElement = { lang: 'en-US' };
stopDoc.querySelector = () => null;
const stopCtx = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        document: stopDoc,
        location: { href: 'https://gemini.google.com/app/test' },
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);
assert.equal(stopCtx.probe(false).generating, false, 'in-message and aria-disabled Stop buttons must not set generating=true');
const activeStop = node('button', { 'aria-label': 'Stop response' }, 'Stop');
const activeStopDoc = node('body', {}, '', node('div', { class: 'input-area-container' }, '', activeStop));
activeStopDoc.readyState = 'complete';
activeStopDoc.documentElement = { lang: 'en-US' };
activeStopDoc.querySelector = (sel) => sel.includes('input-area') ? activeStopDoc.children[0] : null;
const activeStopCtx = vm.runInNewContext(
    `${source}\nglobalThis.__gemlatch`,
    {
        document: activeStopDoc,
        location: { href: 'https://gemini.google.com/app/test' },
        getComputedStyle: () => ({ display: 'block', visibility: 'visible', opacity: '1', pointerEvents: 'auto' }),
    },
);
assert.equal(activeStopCtx.probe(false).generating, true, 'active Stop button in input area must set generating=true');

console.log(`${fixtures.length} approval-card fixtures, approval priority, mixed-token match, clickMention isolation, stop-button hygiene, and full-reply fingerprint passed`);
