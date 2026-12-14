(() => {
  if (globalThis.__gemlatch?.v === 4) return true;
  const S = {
    input: ['div.ql-editor[contenteditable="true"]', 'rich-textarea [contenteditable="true"]', 'div[role="textbox"][contenteditable="true"]'],
    send: ['button[aria-label*="Send"]', 'button[aria-label*="发送"]', 'button[aria-label*="提交"]', 'button[data-test-id="send-button"]', 'button.send-button'],
    stop: ['button[aria-label*="Stop"]', 'button[aria-label*="停止"]', 'button[data-test-id="stop-button"]', 'button.stop-button'],
    msg: ['message-content', '[data-test-id="message-content"]', '.model-response-text', 'model-response', '[data-test-id*="model-response"]'],
    mention: ['[role="option"]', '[role="menuitem"]', 'mat-option', '.mention-item'],
    approval: ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]', 'remy-confirmation-card-v2 button', 'remy-confirmation-card-v2 [role="button"]'],
    mode: ['gem-segmented-button button', 'button[aria-pressed]'],
    picker: ['button[data-test-id="bard-mode-menu-button"]', 'button[aria-label*="mode picker"]', 'button[aria-label*="模式选择器"]', 'button[aria-label*="选择模式"]', 'button[aria-label*="切换模式"]'],
    opt: ['[role="menuitemradio"]', 'gem-menu-item', '[data-test-id^="bard-mode-option-"]', '[role="menuitem"]'],
    uploadBtn: ['button[aria-label*="Upload & tools"]', 'button[aria-label*="Upload"]', 'button[aria-label*="Add files"]', 'button[aria-label*="上传"]', 'button[aria-label*="添加文件"]', 'button[data-test-id="open-upload-menu-button"]', 'button[data-test-id="local-images-files-uploader-button"]'],
    uploadItem: ['.cdk-overlay-container gem-menu-item', '.cdk-overlay-container [role="menuitem"]', 'button[data-test-id="local-images-files-uploader-button"]', 'gem-menu-item', '[role="menuitem"]'],
    preview: ['uploader-file-preview', '[data-test-id*="file-preview"]', '.file-preview-chip', 'file-preview', 'gem-media-attachment'],
  };
  const INLINE_CARDS = 'remy-confirmation-card-v2,gem-banner.remy-confirmation-card-v2';
  const dismissedModals = new WeakSet();
  const isVis = (el) => { if (!el) return false; const r = el.getBoundingClientRect(), s = getComputedStyle(el); return r.width > 0 && r.height > 0 && s.visibility !== 'hidden' && s.display !== 'none'; };
  const queryAll = (root, sel) => {
    if (!root || typeof root.querySelectorAll !== 'function') return [];
    const out = Array.from(root.querySelectorAll(sel));
    if (typeof Node !== 'undefined') for (const h of root.querySelectorAll('*')) if (h.shadowRoot) out.push(...queryAll(h.shadowRoot, sel));
    return out;
  };
  const firstVis = (list, root = document) => { for (const q of list || []) for (const n of queryAll(root, q)) if (isVis(n)) return n; return null; };
  const allVis = (list, root = document) => { for (const q of list || []) { const ns = queryAll(root, q).filter(isVis); if (ns.length) return ns; } return []; };
  const rectPoint = (el) => { const r = el.getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2, w: r.width, h: r.height }; };
  const isDisabledOpt = (el) => {
    if (!el) return true;
    const chk = (n) => /upsell/i.test(n.getAttribute?.('data-test-id') || '') || n.disabled === true || !!n.hasAttribute?.('disabled') || n.getAttribute?.('aria-disabled') === 'true' || !!(n.classList && (n.classList.contains('mat-mdc-menu-item-disabled') || n.classList.contains('disabled')));
    if (chk(el) || el.closest?.('[hidden],[aria-hidden="true"],[inert]')) return true;
    const inner = el.querySelector?.('button,[role="menuitemradio"],[role="menuitem"]');
    return !!(inner && chk(inner));
  };
  const tokenize = (s) => (s || '').replace(/([\x00-\x7f])([^\x00-\x7f])/g, '$1 $2').replace(/([^\x00-\x7f])([\x00-\x7f])/g, '$1 $2').replace(/(\p{Ll})(\p{Lu})/gu, '$1 $2').replace(/(\d)([\p{L}])/gu, '$1 $2').replace(/([\p{L}])(\d)/gu, '$1 $2').toLowerCase().split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  const replyFingerprint = (text) => { let h = 0x811c9dc5; for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 0x01000193); return h >>> 0; };

  function findApprovalCard(doc, sel, isVisible) {
    const controls = 'button,[role="button"]', cards = `dialog,mat-card,[role="dialog"],[role="alertdialog"],[data-test-id*="confirmation"],[data-test-id*="approval"],[data-test-id*="tool-call-card"],${INLINE_CARDS}`;
    const groups = 'mat-card-actions,[role="group"],[data-test-id*="actions"],.card-actions,.confirmation-actions,.approval-actions,.button-group,.button-row', headings = 'h1,h2,h3,h4,h5,h6,[role="heading"],[data-test-id*="title"]';
    const prose = 'message-content,.model-response-text,[data-test-id="message-content"],user-query', broad = 'html,body,main,model-response,[role="main"],[role="log"],[role="toolbar"]';
    const vis = (el) => el && isVisible(el) && !el.closest('[hidden],[aria-hidden="true"],[inert]') && (!el.closest(prose) || (!!el.closest?.(INLINE_CARDS) && !el.closest?.('user-query')));
    const enabled = (el) => !el.disabled && !el.closest('[disabled],[aria-disabled="true"]');
    const lbl = (t) => (t || '').normalize('NFKC').replace(/[‘’]/g, "'").trim().replace(/\s+/g, ' ').replace(/[.!?:。！？：]+$/u, '').toLowerCase();
    const waits = /^(?:waiting for your input|(?:正在)?等待(?:(?:你|您)(?:的)?|用户|使用者)?(?:输入|輸入|确认|確認|操作))$/u;
    const alwaysAllow = /^(?:always allow|allow always|(?:始终|始終|总是|總是)(?:允许|允許))$/u;
    const allow = /^(?:allow(?: once| this time| always)?|always allow|(?:始终|始終|总是|總是|仅|僅|只)?(?:允许|允許)(?:一次|这一次|這一次|此次|这次|這次)?)$/u;
    const deny = /^(?:don't allow|do not allow|deny|decline|reject|不(?:允许|允許)|拒[绝絕])$/u;
    const hasWait = (r) => waits.test(lbl(r.getAttribute('aria-label'))) || [...r.children, ...r.querySelectorAll(headings)].some(n => vis(n) && !n.matches(controls) && (n.children.length === 0 || n.matches(headings)) && waits.test(lbl(n.innerText)));
    const byRegion = new Map();
    for (const c of queryAll(doc, controls)) {
      if (!vis(c) || !enabled(c)) continue;
      const ls = [c.innerText, c.getAttribute('aria-label')].map(lbl);
      const isDeny = ls.some(t => deny.test(t)), isAlways = !isDeny && ls.some(t => alwaysAllow.test(t));
      const isAllow = !isDeny && (isAlways || ls.some(t => allow.test(t)) || (sel || []).some(q => { try { return c.matches(q); } catch (_) { return false; } }));
      const dec = isDeny ? 2 : isAllow ? 1 : 0;
      if (!dec) continue;
      const p = c.parentElement;
      for (const r of [p, p?.closest(groups), p?.closest(cards)]) {
        if (!vis(r) || r.matches(broad)) continue;
        const e = byRegion.get(r) || { mask: 0, allows: [] };
        e.mask |= dec;
        if (isAllow && !e.allows.some(a => a.el === c)) e.allows.push({ el: c, prio: isAlways ? 0 : 1 });
        byRegion.set(r, e);
      }
    }
    for (const [region, e] of byRegion) if (e.mask === 3 || hasWait(region)) { e.allows.sort((a, b) => a.prio - b.prio); return { region, allowButtons: e.allows.map(a => a.el) }; }
    for (const card of queryAll(doc, cards)) {
      if (!vis(card) || card.matches(controls) || !hasWait(card)) continue;
      const cs = Array.from(card.querySelectorAll(controls)).filter(vis);
      if (!cs.length || cs.some(enabled)) return { region: card, allowButtons: [] };
    }
    return null;
  }

  function dismissNonBlockingModals(card) {
    const re = /^(?:got it|dismiss|skip|no thanks|not now|close|later|ok|知道了|跳过|暂不|关闭|以后再说|不用了)$/iu;
    for (const dlg of queryAll(document, 'dialog,[role="dialog"],mat-dialog-container')) {
      if (!isVis(dlg) || dismissedModals.has(dlg)) continue;
      if (card && (dlg === card.region || dlg.contains?.(card.region) || card.region.contains?.(dlg))) continue;
      const btn = Array.from(dlg.querySelectorAll('button,[role="button"]')).find(b => isVis(b) && !b.disabled && re.test((b.innerText || b.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ')));
      if (btn) { dismissedModals.add(dlg); btn.click(); }
    }
  }

  function modeControlLabel(el) {
    for (const v of [el.innerText, el.getAttribute?.('aria-label'), el.getAttribute?.('title'), el.getAttribute?.('data-mode')].filter(Boolean)) {
      const l = String(v).normalize('NFKC').trim().replace(/\s+/g, ' ').toLowerCase();
      if (/^(?:(?:switch to|select|use) )?(chat|task)(?: mode)?$/.test(l)) return l.match(/chat|task/)[0];
      if (/^(?:(?:切换(?:到|为)|选择|使用)\s*)?(?:对话|聊天)(?:模式)?$/u.test(l)) return 'chat';
      if (/^(?:(?:切换(?:到|为)|选择|使用)\s*)?任务(?:模式)?$/u.test(l)) return 'task';
    }
    const tid = el.getAttribute?.('data-test-id') || '';
    if (/mode/i.test(tid)) { const t = tid.toLowerCase().match(/[a-z0-9]+/g) || []; if (t.includes('task')) return 'task'; if (t.includes('chat')) return 'chat'; }
    return null;
  }

  function findModeControls(selectors, input) {
    const cands = new Map(), active = (n) => !!n && (n.getAttribute?.('aria-pressed') === 'true' || n.getAttribute?.('aria-selected') === 'true' || (n.getAttribute?.('aria-current') && n.getAttribute?.('aria-current') !== 'false') || String(n.className?.baseVal ?? n.className ?? '').split(/\s+/).some(t => /^(selected|active|checked|is-selected|is-active)$/i.test(t)));
    for (const q of selectors || []) { try { for (const el of queryAll(document, q)) cands.set(el, true); } catch (_) {} }
    for (const q of ['button', '[role="button"]', '[role="tab"]', '[role="menuitemradio"]', '[role="menuitem"]', '[role="option"]']) for (const el of queryAll(document, q)) if (!cands.has(el)) cands.set(el, false);
    const anc = new Set(); for (let n = input, d = 0; n && d < 10; n = n.parentElement, d++) anc.add(n);
    const main = input?.closest?.('main,[role="main"]') || null;
    return [...cands].flatMap(([el, custom]) => {
      const tag = el.tagName?.toLowerCase(), role = el.getAttribute?.('role');
      if (!(custom || tag === 'button' || ['button', 'tab', 'menuitemradio', 'menuitem', 'option'].includes(role))) return [];
      if (!isVis(el) || el.closest?.('bard-sidenav,side-navigation-content,nav,[role="navigation"],user-query,message-content,model-response,conversation-list,[data-test-id="all-conversations"]') || el.disabled || el.hasAttribute?.('disabled') || el.getAttribute?.('aria-disabled') === 'true') return [];
      const st = getComputedStyle(el); if (st.pointerEvents === 'none' || st.opacity === '0') return [];
      const mode = modeControlLabel(el); if (!mode) return [];
      let sameInputRegion = false; for (let n = el, d = 0; n && d < 10; n = n.parentElement, d++) if (anc.has(n)) { sameInputRegion = true; break; }
      return [{ el, mode, active: active(el) || active(el.parentElement), sameInputRegion, sameMain: !!main && el.closest?.('main,[role="main"]') === main }];
    }).sort((a, b) => Number(b.sameInputRegion) - Number(a.sameInputRegion) || Number(b.sameMain) - Number(a.sameMain));
  }

  function probe(includeReply) {
    const url = location.href || '', lu = url.toLowerCase(), loginRedirect = lu.includes('accounts.google.com') || lu.includes('servicelogin');
    const approvalCard = findApprovalCard(document, S.approval, isVis);
    dismissNonBlockingModals(approvalCard);
    const alertText = queryAll(document, '[role="alert"],[role="dialog"],snack-bar-container,.captcha-container').filter(n => isVis(n) && !n.closest('model-response,message-content,user-query')).map(n => (n.innerText || '').toLowerCase()).join(' ');
    const captcha = lu.includes('/sorry/') || !!document.querySelector('iframe[src*="recaptcha"],iframe[src*="hcaptcha"],iframe[src*="challenges.cloudflare.com"]') || /unusual traffic|verify (?:that )?you are human|人机验证/.test(alertText);
    const rateLimited = /too many requests|rate[- ]limit|usage limit|reached (?:your|the) .*limit|limit for .* reached|请求过于频繁|超出.{0,12}(?:限额|限制)|达到.{0,12}(?:上限|限额)/.test(alertText);
    let retryAfter = 0;
    if (rateLimited) {
      const t = alertText.match(/(?:try again in|retry (?:in|after)|wait|请等待|后重试)\s*(.*)/)?.[1] || alertText;
      for (const m of t.matchAll(/(\d+)\s*(hours?|hrs?|h\b|minutes?|mins?|m\b|seconds?|secs?|s\b|小时|分钟|分|秒)/g)) retryAfter += Number(m[1]) * (/^h|小时/.test(m[2]) ? 3600 : /^m|分/.test(m[2]) ? 60 : 1);
      if (!retryAfter) { const c = t.match(/\b(\d+):(\d\d)(?::(\d\d))?\b/); if (c) retryAfter = c[3] ? Number(c[1]) * 3600 + Number(c[2]) * 60 + Number(c[3]) : Number(c[1]) * 60 + Number(c[2]); }
    }
    const isActiveStop = (b) => isVis(b) && !b.disabled && b.getAttribute?.('aria-disabled') !== 'true' && !b.closest?.('model-response,message-content,user-query,[hidden],[aria-hidden="true"],[inert]');
    const findStopBtn = () => {
      const scope = document.querySelector?.('input-area-v2,.input-area-container') || document;
      for (const q of S.stop) for (const n of queryAll(scope, q)) if (isActiveStop(n)) return n;
      if (scope !== document) {
        for (const q of S.stop) for (const n of queryAll(document, q)) if (isActiveStop(n)) return n;
      }
      return null;
    };
    const input = firstVis(S.input), sendBtn = firstVis(S.send), stopBtn = findStopBtn(), replies = allVis(S.msg);
    const lastText = replies.length ? (replies[replies.length - 1].innerText || '') : '', trimmed = lastText.trim();
    const activeMode = findModeControls(S.mode, input).find(c => c.active && (c.sameInputRegion || c.sameMain));
    let webModel = null;
    const picker = firstVis(S.picker);
    if (picker) {
      const parts = [], w = document.createTreeWalker(picker, NodeFilter.SHOW_TEXT, { acceptNode: n => n.parentElement?.closest('[aria-hidden="true"],mat-icon,gem-icon') ? NodeFilter.FILTER_REJECT : (n.nodeValue?.trim() ? NodeFilter.FILTER_ACCEPT : NodeFilter.FILTER_SKIP) });
      for (let cur; (cur = w.nextNode());) parts.push(cur.nodeValue.trim());
      const txt = parts.join(' ').replace(/\s+/g, ' ').trim() || (picker.innerText || '').trim().replace(/\s+/g, ' ');
      if (txt) webModel = txt;
      else { const m = (picker.getAttribute('aria-label') || '').match(/(?:currently|当前(?:为|模式|模型)?[：:]?)\s*(.+)$/i); if (m?.[1]) webModel = m[1].replace(/^[“"']+|[”"']+$/g, '').trim(); }
    }
    const pageLang = document.documentElement?.lang ? String(document.documentElement.lang).trim() : '';
    return {
      url, page_lang: pageLang || null, ready_state: document.readyState || '', logged_in: !loginRedirect && !!input, login_redirect: loginRedirect,
      captcha_required: captcha, rate_limited: rateLimited, retry_after_sec: rateLimited && retryAfter > 0 ? Math.min(86400, retryAfter) : null,
      input_ready: !!input, send_enabled: !!(sendBtn && !sendBtn.disabled && sendBtn.getAttribute('aria-disabled') !== 'true'),
      generating: !!stopBtn, approval_card_visible: !!approvalCard, reply_count: replies.length, last_reply_len: trimmed.length,
      last_reply_fingerprint: replyFingerprint(lastText), last_reply_preview: trimmed.slice(-240), last_reply: includeReply ? lastText : null,
      ui_mode: activeMode ? activeMode.mode : null, web_model: webModel, user_query_count: queryAll(document, 'user-query,[data-test-id="user-query"],.user-query-container').length,
    };
  }

  function clearInput() {
    const el = firstVis(S.input); if (!el) return false;
    if (!(el.innerText || '').trim().length) return true;
    el.focus(); const sel = window.getSelection();
    if (sel) { const r = document.createRange(); r.selectNodeContents(el); sel.removeAllRanges(); sel.addRange(r); }
    if (document.execCommand) document.execCommand('delete', false);
    if ((el.innerText || '').trim().length > 0) { el.textContent = ''; el.dispatchEvent(new InputEvent('input', { bubbles: true, inputType: 'deleteContentBackward' })); }
    return true;
  }
  function insertText(chunk) {
    const el = firstVis(S.input); if (!el) return false;
    el.focus(); const sel = window.getSelection();
    if (sel && !el.contains(sel.anchorNode)) { const r = document.createRange(); r.selectNodeContents(el); r.collapse(false); sel.removeAllRanges(); sel.addRange(r); }
    const before = (el.innerText || '').length;
    if ((document.execCommand && document.execCommand('insertText', false, chunk)) || (el.innerText || '').length > before) {
      el.dispatchEvent(new InputEvent('input', { bubbles: true, data: chunk, inputType: 'insertText' })); return true;
    }
    return false;
  }
  function locateModelOption(needles, domClick) {
    if (!needles?.length) return null;
    const vis = [];
    for (const q of S.opt) for (const el of queryAll(document, q)) {
      if (!isVis(el) || isDisabledOpt(el)) continue;
      const st = getComputedStyle(el); if (st.opacity === '0' || st.pointerEvents === 'none') continue;
      vis.push({ el, toks: tokenize(el.innerText || el.getAttribute('aria-label') || '') });
    }
    const m = vis.find(({ toks }) => toks.length === needles.length && needles.every((n, i) => toks[i] === n)) || vis.find(({ toks }) => needles.every(n => toks.includes(n)));
    if (!m) return null;
    m.el.scrollIntoView?.({ block: 'center', inline: 'center' });
    const pt = rectPoint(m.el); if (domClick) m.el.click(); return pt;
  }
  function listModelOptions() {
    const out = [], seen = new Set();
    for (const q of S.opt) for (const el of queryAll(document, q)) {
      if (!isVis(el)) continue;
      const label = (el.innerText || el.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ');
      if (label && !seen.has(label)) { seen.add(label); out.push({ label, disabled: isDisabledOpt(el) }); }
    }
    return out;
  }
  function probeAttachments() {
    const scope = document.querySelector('input-area-v2,.input-area-container') || document;
    let matched = allVis(S.preview, scope); if (!matched.length && scope !== document) matched = allVis(S.preview, document);
    const spin = 'mat-spinner,mat-progress-spinner,mat-progress-bar,[role="progressbar"],.loading-spinner';
    const loading = queryAll(scope, spin).some(isVis) || matched.some(n => queryAll(n, spin).some(isVis));
    let images_ready = true, upload_error = '';
    for (const n of matched) for (const img of n.querySelectorAll('img')) if (isVis(img) && (!img.complete || img.naturalWidth <= 0)) images_ready = false;
    const quota = queryAll(document, 'freemium-file-upload-quota-exceeded-disclaimer').find(isVis);
    if (quota) upload_error = (quota.innerText || 'file upload quota exceeded').trim();
    else {
      const kws = ['failed', 'error', 'unsupported', 'too large', "can't upload", 'cannot upload', 'limit', 'exceeded', '失败', '不支持', '过大', '上限'];
      for (const el of queryAll(document, 'snack-bar-container,[role="alert"]')) {
        if (!isVis(el) || el.closest('model-response,message-content,user-query')) continue;
        const txt = (el.innerText || '').trim(); if (kws.some(k => txt.toLowerCase().includes(k))) { upload_error = txt; break; }
      }
    }
    return { preview_count: matched.length, loading, images_ready, upload_error };
  }
  function startObserver() {
    if (globalThis.__gemlatchObs || typeof MutationObserver === 'undefined' || !document.body) return false;
    let timer = null;
    const obs = new MutationObserver(() => { if (!timer) timer = setTimeout(() => { timer = null; try { globalThis.__gemlatchNotify?.('dom'); } catch (_) {} }, 120); });
    obs.observe(document.body, { childList: true, subtree: true, attributes: true, attributeFilter: ['aria-disabled', 'disabled', 'hidden', 'aria-hidden', 'aria-pressed'] });
    globalThis.__gemlatchObs = obs; return true;
  }

  function clickMention(t) {
    const items = allVis(S.mention);
    if (!items.length) return false;
    const norm = (s) => (s || '').trim().toLowerCase().replace(/^@+/, '');
    const firstLine = (el) => norm((el.innerText || '').split(/\r?\n/)[0] || '');
    const fullText = (el) => norm(el.innerText || el.getAttribute?.('aria-label') || '');
    const target = norm(t);
    if (!target) return false;
    const m =
      items.find(el => firstLine(el) === target) ||
      items.find(el => fullText(el) === target) ||
      items.find(el => firstLine(el).split(/\s+/)[0] === target) ||
      items.find(el => fullText(el).includes(target));
    if (!m) return false;
    m.click();
    return true;
  }

  globalThis.__gemlatch = {
    v: 4, probe, clearInput, insertText, locateModelOption, listModelOptions, probeAttachments, startObserver, findApprovalCard, replyFingerprint, findModeControls, modeControlLabel,
    hasVisibleApprovalCard: (doc, sel, vis) => !!findApprovalCard(doc, sel, vis),
    readLastReply: () => { const ns = allVis(S.msg); return ns.length ? (ns[ns.length - 1].innerText || '') : ''; },
    isSendReady: () => { const b = firstVis(S.send); return !!(b && !b.disabled && b.getAttribute('aria-disabled') !== 'true'); },
    inputIsEmpty: () => { const el = firstVis(S.input); return !!(el && !(el.innerText || '').trim().length); },
    focusInput: () => { const el = firstVis(S.input); if (!el) return false; el.focus(); return true; },
    clickMention,
    clickSend: () => { const b = firstVis(S.send); if (!b || b.disabled || b.getAttribute('aria-disabled') === 'true') return false; b.click(); return true; },
    locateMode: (t, dc) => { const c = findModeControls(S.mode, firstVis(S.input)).find(x => x.mode === t && (x.sameInputRegion || x.sameMain)); if (!c) return null; c.el.scrollIntoView?.({ block: 'center', inline: 'center' }); const pt = rectPoint(c.el); if (dc) c.el.click(); return pt; },
    locateModelPicker: (dc) => { const b = firstVis(S.picker); if (!b) return null; const pt = rectPoint(b); if (dc) b.click(); return pt; },
    clickThinkingMenu: () => { const t = queryAll(document, 'gem-menu-item[role="menuitem"],[role="menuitem"]').find(el => isVis(el) && ((el.innerText || '').includes('思考等级') || (el.innerText || '').toLowerCase().includes('thinking'))); if (!t) return false; t.click(); return true; },
    selectThinkingTier: (toks) => {
      const rs = queryAll(document, '[role="menuitemradio"]').filter(el => isVis(el) && !(el.getAttribute('data-test-id') || '').startsWith('bard-mode-option-'));
      if (!rs.length) return null;
      const t = rs.find(el => { const s = (el.innerText || '').trim().toLowerCase(); return toks.some(k => s.split(/\s+/).includes(k) || s.startsWith(k)); }) || rs[rs.length - 1];
      if (t.getAttribute('aria-checked') !== 'true' && t.getAttribute('aria-disabled') !== 'true') t.click();
      return (t.innerText || '').trim().replace(/\s+/g, ' ');
    },
    clickApproval: () => { const f = findApprovalCard(document, S.approval, isVis); if (!f || !f.allowButtons.length) return false; f.allowButtons[0].click(); return true; },
    locateUploadButton: () => { for (const q of S.uploadBtn) for (const b of queryAll(document, q)) { if (!isVis(b)) continue; const r = b.getBoundingClientRect(); if (r.width > 10 && r.height > 10) return rectPoint(b); } return null; },
    locateUploadMenuItem: () => {
      for (const q of S.uploadItem) for (const el of queryAll(document, q)) {
        if (!isVis(el)) continue; const r = el.getBoundingClientRect(); if (r.width <= 20 || r.height <= 20) continue;
        const tid = el.getAttribute('data-test-id') || '', txt = ((el.innerText || '') + ' ' + (el.getAttribute('aria-label') || '')).toLowerCase();
        if (tid === 'local-images-files-uploader-button' || /upload files?|from computer|上传文件|从电脑上传/.test(txt) || (txt.includes('上传') && !/drive|云端硬盘|more uploads|github|code/.test(txt))) return rectPoint(el);
      }
      return null;
    },
    locateModelOptionPoint: (sel, needles, dc) => { if (sel?.length) S.opt = sel; return locateModelOption(needles, dc); },
  };
  return true;
})();
