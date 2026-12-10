//! GitHub, which is OAuth 2 and not OpenID Connect: the user is read from its API
//! over TLS. The email is the primary one, and verified only if GitHub says so.

use lynx_client::Client;
use lynx_core::{BoxFuture, Result};
use serde_json::Value;

use crate::oauth::{OAuth, failed, text};
use crate::{Provider, SocialUser};

const AUTHORIZE: &str = "https://github.com/login/oauth/authorize";
const TOKEN: &str = "https://github.com/login/oauth/access_token";
const API: &str = "https://api.github.com";

pub struct GitHub {
    oauth: OAuth,
}

impl GitHub {
    pub fn new(
        client: &Client,
        id: &str,
        secret: &str,
        scopes: Option<Vec<String>>,
        parameters: Vec<(String, String)>,
    ) -> Result<Self> {
        let scopes = scopes.unwrap_or_else(|| ["read:user", "user:email"].map(str::to_owned).to_vec());
        Ok(Self {
            oauth: OAuth::new(client, "github", id, secret, scopes, parameters)?,
        })
    }
}

impl Provider for GitHub {
    fn name(&self) -> &str {
        &self.oauth.name
    }

    fn authorization_url<'a>(
        &'a self,
        redirect_uri: &'a str,
        state: &'a str,
        challenge: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            Ok(self
                .oauth
                .authorization_url(AUTHORIZE, redirect_uri, state, challenge, None))
        })
    }

    fn user<'a>(
        &'a self,
        code: &'a str,
        redirect_uri: &'a str,
        verifier: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<SocialUser>> {
        Box::pin(async move {
            let name = &self.oauth.name;
            let token = self.oauth.exchange(TOKEN, None, code, redirect_uri, verifier).await?;
            let Some(access) = text(&token, "access_token") else {
                return Err(failed(name, "exchanging the code", 200, "no access_token"));
            };
            let headers = [("X-GitHub-Api-Version", "2022-11-28")];
            let user = self
                .oauth
                .api(&format!("{API}/user"), &access, "reading the user", &headers)
                .await?;
            let (mut email, mut verified) = (None, false);
            if self.oauth.scopes.iter().any(|s| s == "user:email") {
                let list = self
                    .oauth
                    .api(
                        &format!("{API}/user/emails"),
                        &access,
                        "reading the email addresses",
                        &headers,
                    )
                    .await?;
                for address in list.as_array().into_iter().flatten() {
                    if address.get("primary") == Some(&Value::Bool(true))
                        && let Some(found) = text(address, "email")
                    {
                        email = Some(found.to_lowercase());
                        verified = address.get("verified") == Some(&Value::Bool(true));
                    }
                }
            }
            let Some(id) = text(&user, "id") else {
                return Err(failed(name, "reading the user", 200, "no id"));
            };
            Ok(SocialUser {
                provider: name.clone(),
                id,
                verified_email: email.is_some() && verified,
                email,
                name: text(&user, "name").or_else(|| text(&user, "login")).unwrap_or_default(),
                avatar: text(&user, "avatar_url"),
            })
        })
    }
}
