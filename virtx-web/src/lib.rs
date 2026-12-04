//! virtx-core's client in a browser: each of its calls by name, as [`virtx_core::Client::call`]
//! makes it, exported to JavaScript, where `index.js` makes the package's classes of them.
//!
//! What JavaScript is answered with is JSON, as text, and what it is refused with is a
//! [`Failure`]'s JSON, as the C ABI writes both.

#![cfg(target_arch = "wasm32")]

use std::{cell::RefCell, rc::Rc, sync::Arc};

use futures_util::{StreamExt, stream::LocalBoxStream};
use js_sys::{Promise, Uint8Array};
use serde_json::Value;
use virtx_core::{Auth, Error, Failure};
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::future_to_promise;

/// `error` as JavaScript is refused with: its [`Failure`]'s JSON.
fn refusal(error: Error) -> JsValue {
    let failure = serde_json::to_string(&Failure::from(error)).expect("a failure encodes");
    JsValue::from_str(&failure)
}

/// `auth` read as `{"type": "bearer", "token": "..."}`, or none.
fn auth(auth: Option<String>) -> Result<Auth, JsValue> {
    match auth {
        None => Ok(Auth::None),
        Some(auth) => {
            serde_json::from_str(&auth).map_err(|e| refusal(Error::Client(format!("an auth: {e}"))))
        }
    }
}

/// A client of one server over HTTP, shared by every hold `clone` takes.
#[wasm_bindgen]
pub struct Client(Arc<virtx_core::Client>);

#[wasm_bindgen]
impl Client {
    /// Reach the server at `url`, sending `auth`, `{"type": "bearer", "token": "..."}` as
    /// JSON or none, with every request.
    pub fn connect(url: &str, auth: Option<String>) -> Result<Client, JsValue> {
        let client = virtx_core::Client::connect(url, self::auth(auth)?).map_err(refusal)?;
        Ok(Client(Arc::new(client)))
    }

    /// Send `auth` with every request from now on, as `connect` takes it.
    #[wasm_bindgen(js_name = setAuth)]
    pub fn set_auth(&self, auth: Option<String>) -> Result<(), JsValue> {
        self.0.set_auth(self::auth(auth)?).map_err(refusal)
    }

    /// Name `project` in every request from now on; none for the user's own.
    #[wasm_bindgen(js_name = setProject)]
    pub fn set_project(&self, project: Option<String>) -> Result<(), JsValue> {
        self.0.set_project(project.as_deref()).map_err(refusal)
    }

    /// Another hold of the same client.
    #[allow(clippy::should_implement_trait)]
    pub fn clone(&self) -> Client {
        Client(Arc::clone(&self.0))
    }

    /// The call `name` given `args`, its arguments as JSON, and `data`, the content
    /// `write_file` writes: a promise of its answer's bytes.
    pub fn call(&self, name: String, args: Vec<u8>, data: Vec<u8>) -> Promise {
        let client = Arc::clone(&self.0);
        future_to_promise(async move {
            match client.call(&name, &args, &data).await {
                Ok(answer) => Ok(Uint8Array::from(&answer[..]).into()),
                Err(error) => Err(refusal(error)),
            }
        })
    }

    /// The call `name` that answers item by item, given `args` as `call` is.
    #[wasm_bindgen(js_name = callStream)]
    pub fn call_stream(&self, name: &str, args: &[u8]) -> Items {
        let items = Arc::clone(&self.0).call_stream(name, args).boxed_local();
        Items(Rc::new(RefCell::new(Some(items))))
    }

    /// Let go of this hold; the last ends the client. A promise that settles once it has.
    pub fn close(self) -> Promise {
        future_to_promise(async move {
            if let Some(client) = Arc::into_inner(self.0) {
                client.close().await;
            }
            Ok(JsValue::UNDEFINED)
        })
    }
}

/// A call's items, held between `next`s: taken out while one waits.
type Held = Rc<RefCell<Option<LocalBoxStream<'static, Result<Value, Error>>>>>;

/// The items of a call that answers item by item, taken one `next` at a time.
#[wasm_bindgen]
pub struct Items(Held);

#[wasm_bindgen]
impl Items {
    /// A promise of the next item, as JSON text, or of `undefined` once there are no more; or
    /// refused with why it failed, after which there are none. One at a time: a `next` while
    /// another waits is refused.
    pub fn next(&self) -> Promise {
        let held = Rc::clone(&self.0);
        future_to_promise(async move {
            let taken = held.borrow_mut().take();
            let Some(mut items) = taken else {
                return Err(refusal(Error::Client("a next is waiting already".into())));
            };
            let item = items.next().await;
            *held.borrow_mut() = Some(items);
            match item {
                None => Ok(JsValue::UNDEFINED),
                Some(Ok(item)) => Ok(JsValue::from_str(&item.to_string())),
                Some(Err(error)) => Err(refusal(error)),
            }
        })
    }
}
