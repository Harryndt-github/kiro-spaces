(() => {
  const MAX = 150;
  const vw = innerWidth, vh = innerHeight;
  document.querySelectorAll('[data-ks]').forEach(e => e.removeAttribute('data-ks'));
  const sel = 'a[href],button,input,select,textarea,summary,[role=button],[role=link],[role=checkbox],[role=tab],[role=menuitem],[role=option],[role=switch],[role=combobox],[role=textbox],[contenteditable=true],[onclick],[tabindex]:not([tabindex="-1"])';
  const clean = s => (s || '').replace(/\s+/g, ' ').trim();
  const labelOf = e => {
    if (e.labels && e.labels[0]) return clean(e.labels[0].innerText);
    const id = e.getAttribute('aria-labelledby');
    if (id) { const l = document.getElementById(id); if (l) return clean(l.innerText); }
    return '';
  };
  const out = [];
  const forms = [];
  const formIndex = f => { let i = forms.findIndex(x => x.el === f); if (i < 0) { i = forms.length; forms.push({ el: f }); } return i; };
  let n = 0;
  for (const e of document.querySelectorAll(sel)) {
    if (out.length >= MAX) break;
    const r = e.getBoundingClientRect();
    const st = getComputedStyle(e);
    if (r.width < 2 || r.height < 2 || st.visibility === 'hidden' || st.display === 'none' || +st.opacity === 0) continue;
    if (e.type === 'hidden') continue;
    const inView = r.bottom > 0 && r.right > 0 && r.top < vh && r.left < vw;
    n += 1;
    e.setAttribute('data-ks', String(n));
    const tag = e.tagName.toLowerCase();
    const o = { id: n, tag };
    const role = e.getAttribute('role'); if (role) o.role = role;
    if (e.type && tag === 'input') o.type = e.type;
    const text = clean(e.innerText || e.value && tag !== 'input' && e.value || '').slice(0, 100);
    if (text) o.text = text;
    const label = clean(e.getAttribute('aria-label') || labelOf(e) || e.getAttribute('title') || e.getAttribute('alt') || '').slice(0, 80);
    if (label && label !== text) o.label = label;
    if (e.placeholder) o.placeholder = clean(e.placeholder).slice(0, 60);
    if (e.name) o.name = e.name;
    if (tag === 'input' || tag === 'textarea') { if (e.type === 'password') o.value = e.value ? '••••' : ''; else if (e.value) o.value = String(e.value).slice(0, 80); }
    if (tag === 'select') { o.value = e.value; o.options = [...e.options].slice(0, 25).map(x => clean(x.text)); }
    if (e.checked) o.checked = true;
    if (e.disabled) o.disabled = true;
    if (tag === 'a') { const h = e.getAttribute('href'); if (h && !h.startsWith('javascript')) o.href = h.slice(0, 120); }
    if (!inView) o.offscreen = true;
    const f = e.form || e.closest('form');
    if (f) o.form = formIndex(f);
    out.push(o);
  }
  const text = clean(document.body ? document.body.innerText : '').slice(0, 5000);
  const formInfo = forms.map(({ el }) => ({
    password: !!el.querySelector('input[type=password]'),
    submit: [...el.querySelectorAll('button:not([type=button]):not([type=reset]),input[type=submit],input[type=image]')]
      .map(b => clean(b.innerText || b.value || b.getAttribute('aria-label') || b.title || '')).filter(Boolean).join(' / ').slice(0, 120),
    action: (el.getAttribute('action') || '').slice(0, 120),
  }));
  const act = document.activeElement;
  const focused = act && act.getAttribute && act.getAttribute('data-ks') ? +act.getAttribute('data-ks') : null;
  return {
    url: location.href, title: document.title, elements: out, text, forms: formInfo, focused,
    scroll: { y: Math.round(scrollY), max: Math.max(0, Math.round(document.documentElement.scrollHeight - vh)) },
  };
})()
