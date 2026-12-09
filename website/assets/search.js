// Client-side search over the generated API index. No external dependencies.
(function () {
  const input = document.getElementById('api-search');
  const results = document.getElementById('api-results');
  const index = window.WARDROBE_SEARCH_INDEX || [];
  if (!input || !results) return;

  function score(entry, terms) {
    const name = entry.name.toLowerCase();
    const path = entry.path.toLowerCase();
    let total = 0;
    for (const term of terms) {
      if (name === term) total += 100;
      else if (name.startsWith(term)) total += 40;
      else if (name.includes(term)) total += 20;
      else if (path.includes(term)) total += 5;
      else return 0;
    }
    return total - name.length * 0.01;
  }

  function render() {
    const terms = input.value.trim().toLowerCase().split(/\s+/).filter(Boolean);
    results.replaceChildren();
    if (!terms.length) return;
    const matches = index
      .map((entry) => [score(entry, terms), entry])
      .filter(([value]) => value > 0)
      .sort((a, b) => b[0] - a[0])
      .slice(0, 40);
    if (!matches.length) {
      const empty = document.createElement('li');
      empty.className = 'empty';
      empty.textContent = 'No matching symbols or sections.';
      results.append(empty);
      return;
    }
    for (const [, entry] of matches) {
      const item = document.createElement('li');
      const link = document.createElement('a');
      link.href = entry.url;
      const lang = document.createElement('span');
      lang.className = 'lang lang-' + entry.lang.toLowerCase();
      lang.textContent = entry.lang;
      const name = document.createElement('code');
      name.textContent = entry.name;
      const detail = document.createElement('span');
      detail.className = 'detail';
      detail.textContent = entry.kind + ' · ' + entry.path;
      link.append(lang, name, detail);
      item.append(link);
      results.append(item);
    }
  }

  input.addEventListener('input', render);
  const query = new URLSearchParams(window.location.search).get('q');
  if (query) {
    input.value = query;
    render();
  }
})();
