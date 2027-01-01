//! The wire client's JSON helpers discard headers on refusal. Send through its
//! authenticated retry loop and read the final Retry-After before decoding the body.

use http::{Method, Request, Response, header};
use http_body_util::BodyExt as _;
use http_over_x::{Body, full};
use serde::{Serialize, de::DeserializeOwned};

use crate::{Client, Error};

impl Client {
    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<Response<Body>, Error> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ACCEPT, "application/json");
        let bytes = match body {
            Some(value) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                serde_json::to_vec(value).map_err(|e| Error::Client(e.to_string()))?
            }
            None => Vec::new(),
        };
        let request = request
            .body(full(bytes))
            .map_err(|e| Error::Client(format!("not a request: {e}")))?;
        let response = self.send(request).await?;
        if !response.status().is_success() {
            return Err(Error::refused(response).await);
        }
        Ok(response)
    }

    pub(crate) async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Error> {
        let response = self.request(Method::GET, path, None::<&()>).await?;
        Ok(http_over_x::json(response).await?)
    }

    pub(crate) async fn json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &impl Serialize,
    ) -> Result<T, Error> {
        let response = self.request(method, path, Some(body)).await?;
        Ok(http_over_x::json(response).await?)
    }

    pub(crate) async fn empty(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<(), Error> {
        self.request(method, path, body)
            .await?
            .into_body()
            .collect()
            .await
            .map_err(|e| Error::Transport(format!("reading the response: {e}")))?;
        Ok(())
    }
}
