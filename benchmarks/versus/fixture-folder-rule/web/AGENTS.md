# Rules for pages

- No text in a page. Every text a member sees goes through `t("key")`.
- A new key goes into every file in `web/locales/`, with a real translation, and the keys stay in
  alphabetical order.
- A button that cannot be undone has the class `danger` and a `data-confirm` attribute with a question,
  whose key starts with `confirm.`.
