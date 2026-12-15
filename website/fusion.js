// Each tier starts on its desktop preview path. Keep the path tabs independently selectable.
for (const tier of document.querySelectorAll('#fusion input[name="tier"]')) {
  const path = document.getElementById(tier.value);
  tier.addEventListener("change", path.click.bind(path));
}
