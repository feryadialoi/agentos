def render(t):
    return f"""<h1>{t("settings.title")}</h1>
<form method="post" action="/account/sign-out">
  <button>{t("settings.sign_out")}</button>
</form>
"""
