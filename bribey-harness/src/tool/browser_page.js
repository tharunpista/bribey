// Runs in a script world of its own: the page shares the elements but cannot see or change what is here.
globalThis.bribey = (() => {
  const SELECTOR = 'a[href],button,input,select,textarea,summary,[contenteditable=""],[contenteditable=true],[onclick],' +
    ['button', 'link', 'checkbox', 'radio', 'switch', 'tab', 'menuitem', 'option', 'combobox', 'textbox', 'searchbox'].map(r => `[role=${r}]`).join();
  const PRESSED = ['button', 'submit', 'reset', 'image'];
  let list = [];
  const editable = el => el.isContentEditable || el.matches('textarea,[role=textbox],[role=searchbox]') || (el.matches('input') && !PRESSED.concat('checkbox', 'radio', 'range', 'color', 'file').includes(el.type));
  const secret = el => el.matches('input,textarea') && (el.type === 'password' || /password|one-time-code|cc-/.test(el.autocomplete || ''));
  const flat = text => (text || '').replace(/\s+/g, ' ').trim();
  const label = el => {
    const named = (el.getAttribute('aria-labelledby') || '').split(/\s+/).map(id => id && document.getElementById(id)?.innerText);
    const own = editable(el) || el.matches('select') ? '' : el.innerText;
    const parts = [el.getAttribute('aria-label'), ...named, ...[...(el.labels || [])].map(l => flat(l.innerText).replace(flat(el.innerText), '')), own,
      PRESSED.includes(el.type) ? el.value : '', el.placeholder, el.title, el.alt, own ? '' : el.querySelector('img[alt]')?.alt];
    const words = [...new Set(parts.map(flat).filter(Boolean))];
    return words.join(' / ') || (editable(el) ? el.name || '' : '');
  };
  const control = el => {
    const form = el.form;
    const sends = form && form.method === 'post' && (el.type === 'submit' || el.type === 'image');
    const role = sends ? 'submit button' : editable(el) ? 'field' : el.getAttribute('role') || (el.matches('a') ? 'link' : el.matches('input') ? el.type : el.tagName.toLowerCase());
    const hidden = secret(el);
    const value = hidden ? '' : el.matches('select') ? el.selectedOptions[0]?.text : ['checkbox', 'radio'].includes(el.type) ? (el.checked ? 'on' : 'off')
      : el.matches('input,textarea') ? (PRESSED.includes(el.type) ? '' : el.value) : editable(el) ? el.innerText : '';
    return {role: (el.disabled ? 'disabled ' : '') + role, label: label(el).slice(0, 400), value: String(value || '').slice(0, 400), secret: hidden};
  };
  const visible = el => el.getClientRects().length > 0 && el.checkVisibility({visibilityProperty: true, opacityProperty: true});
  return {
    control: i => list[i]?.isConnected ? control(list[i]) : null,
    read: (find, max) => {
      list = [];
      let more = false;
      for (const el of document.querySelectorAll(SELECTOR)) {
        if (!visible(el) || (find && !label(el).toLowerCase().includes(find.toLowerCase()))) continue;
        if (list.length >= max) { more = true; break; }
        list.push(el);
      }
      return {title: document.title, controls: list.map(control), more};
    },
    text: (from, max) => {
      const all = document.body?.innerText || '';
      return {text: all.slice(from, from + max), total: all.length};
    },
    act: (i, action, text) => {
      const el = list[i];
      if (el.disabled) return 'disabled';
      el.scrollIntoView({block: 'center'});
      if (action === 'click') {
        // A new tab would be out of sight of the next read.
        if (el.target) el.target = '_self';
        el.click();
        return 'done';
      }
      if (action === 'type' && el.matches('select')) {
        const option = [...el.options].find(o => o.text.trim().toLowerCase() === text.trim().toLowerCase());
        if (!option) return 'no option';
        el.value = option.value;
        for (const event of ['input', 'change']) el.dispatchEvent(new Event(event, {bubbles: true}));
        return 'done';
      }
      if (action === 'type' && !editable(el)) return 'not a field';
      el.focus();
      if (action === 'type') el.select ? el.select() : getSelection().selectAllChildren(el);
      // What is typed goes to the focused element, which the page can change.
      return document.activeElement === el ? 'focused' : 'not focused';
    },
  };
})();
undefined
