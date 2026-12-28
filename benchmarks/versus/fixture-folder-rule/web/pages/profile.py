def render(t):
    return f"""<h1>{t("profile.title")}</h1>
<form method="post" action="/account/save">
  <label>{t("profile.name")} <input name="name"></label>
  <button>{t("profile.save")}</button>
</form>
"""
