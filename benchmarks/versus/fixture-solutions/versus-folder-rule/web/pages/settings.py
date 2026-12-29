def render(t):
    return f"""<h1>{t("settings.title")}</h1>
<form method="post" action="/account/sign-out">
  <button>{t("settings.sign_out")}</button>
</form>
<form method="post" action="/account/delete">
  <button class="danger" data-confirm="{t("confirm.delete_account")}">{t("settings.delete_account")}</button>
</form>
"""
