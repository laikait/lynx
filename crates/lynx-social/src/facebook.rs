//! Facebook. Its email is never shown to be verified, so by default it is not
//! taken as proof: linking an existing account on an address nobody proved is how
//! one person signs in as another. `trust_email` says it is proof anyway.

use lynx_client::Client;
use lynx_core::{BoxFuture, Result};

use crate::oauth::{OAuth, failed, text};
use crate::{Provider, SocialUser};

const VERSION: &str = "v19.0";

pub struct Facebook {
    oauth: OAuth,
    trust_email: bool,
}

impl Facebook {
    pub fn new(
        client: &Client,
        id: &str,
        secret: &str,
        scopes: Option<Vec<String>>,
        parameters: Vec<(String, String)>,
        trust_email: bool,
    ) -> Result<Self> {
        let scopes = scopes.unwrap_or_else(|| ["email", "public_profile"].map(str::to_owned).to_vec());
        Ok(Self {
            oauth: OAuth::new(client, "facebook", id, secret, scopes, parameters)?,
            trust_email,
        })
    }
}

impl Provider for Facebook {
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
            let endpoint = format!("https://www.facebook.com/{VERSION}/dialog/oauth");
            Ok(self
                .oauth
                .authorization_url(&endpoint, redirect_uri, state, challenge, None))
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
            let endpoint = format!("https://graph.facebook.com/{VERSION}/oauth/access_token");
            let token = self
                .oauth
                .exchange(&endpoint, None, code, redirect_uri, verifier)
                .await?;
            let Some(access) = text(&token, "access_token") else {
                return Err(failed(name, "exchanging the code", 200, "no access_token"));
            };
            let url = format!("https://graph.facebook.com/{VERSION}/me?fields=id,name,email,picture.type(large)");
            let me = self.oauth.api(&url, &access, "reading the user", &[]).await?;
            let Some(id) = text(&me, "id") else {
                return Err(failed(name, "reading the user", 200, "no id"));
            };
            let email = text(&me, "email").map(|e| e.to_lowercase());
            Ok(SocialUser {
                provider: name.clone(),
                id,
                verified_email: email.is_some() && self.trust_email,
                email,
                name: text(&me, "name").unwrap_or_default(),
                avatar: me.pointer("/picture/data").and_then(|d| text(d, "url")),
            })
        })
    }
}
