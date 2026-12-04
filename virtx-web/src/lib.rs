//! virtx-core's client in a browser: each of its calls by name, as [`virtx_core::Client::call`]
//! makes it, exported to JavaScript, where `index.js` makes the package's classes of them.
//!
//! What JavaScript is answered with is JSON, as text, and what it is refused with is a
//! [`Failure`]'s JSON, as the C ABI writes both.

#![cfg(target_arch = "wasm32")]

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    future::Future,
    rc::{Rc, Weak},
    sync::Arc,
};

use futures_util::{
    StreamExt,
    future::{AbortHandle, Abortable},
    stream::LocalBoxStream,
};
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

/// What a call still open when the client ends is refused with, as virtx-node's is.
fn ended() -> Error {
    Error::Transport("the call ended before it finished".into())
}

/// Where a call's items are held between `next`s: taken out while one waits.
type Slot = RefCell<Option<LocalBoxStream<'static, Result<Value, Error>>>>;

/// What every hold of one client shares: the client, how many holds are left, and what the last
/// one's `close` ends -- each call waiting, and each call's items.
struct Shared {
    client: Arc<virtx_core::Client>,
    holds: Cell<usize>,
    /// The calls waiting, each by its number; `None` once the client has ended.
    waiting: RefCell<Option<HashMap<u64, AbortHandle>>>,
    next: Cell<u64>,
    /// Each call's items not yet let go of.
    items: RefCell<Vec<Weak<Slot>>>,
}

impl Shared {
    /// `call` run until it answers, or refused with [`ended`] once the client ends, which drops
    /// it and with it its fetch.
    async fn run<T>(&self, call: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        let number = self.next.get();
        self.next.set(number + 1);
        let (abort, registration) = AbortHandle::new_pair();
        match self.waiting.borrow_mut().as_mut() {
            Some(waiting) => waiting.insert(number, abort),
            None => return Err(ended()),
        };
        let answer = Abortable::new(call, registration).await;
        if let Some(waiting) = self.waiting.borrow_mut().as_mut() {
            waiting.remove(&number);
        }
        answer.unwrap_or_else(|_| Err(ended()))
    }

    /// End the client: every call waiting refused, and every call's items let go of, which ends
    /// their fetches.
    fn end(&self) {
        let waiting = self.waiting.borrow_mut().take();
        for abort in waiting.into_iter().flat_map(HashMap::into_values) {
            abort.abort();
        }
        for items in self.items.borrow_mut().drain(..) {
            if let Some(items) = items.upgrade() {
                items.borrow_mut().take();
            }
        }
    }
}

/// A client of one server over HTTP: one hold of it, of those `clone` takes.
#[wasm_bindgen]
pub struct Client(Rc<Shared>);

#[wasm_bindgen]
impl Client {
    /// Reach the server at `url`, sending `auth`, `{"type": "bearer", "token": "..."}` as
    /// JSON or none, with every request.
    pub fn connect(url: &str, auth: Option<String>) -> Result<Client, JsValue> {
        let client = virtx_core::Client::connect(url, self::auth(auth)?).map_err(refusal)?;
        Ok(Client(Rc::new(Shared {
            client: Arc::new(client),
            holds: Cell::new(1),
            waiting: RefCell::new(Some(HashMap::new())),
            next: Cell::new(0),
            items: RefCell::new(Vec::new()),
        })))
    }

    /// Send `auth` with every request from now on, as `connect` takes it.
    #[wasm_bindgen(js_name = setAuth)]
    pub fn set_auth(&self, auth: Option<String>) -> Result<(), JsValue> {
        self.0.client.set_auth(self::auth(auth)?).map_err(refusal)
    }

    /// Name `project` in every request from now on; none for the user's own.
    #[wasm_bindgen(js_name = setProject)]
    pub fn set_project(&self, project: Option<String>) -> Result<(), JsValue> {
        self.0
            .client
            .set_project(project.as_deref())
            .map_err(refusal)
    }

    /// Another hold of the same client.
    #[allow(clippy::should_implement_trait)]
    pub fn clone(&self) -> Client {
        self.0.holds.set(self.0.holds.get() + 1);
        Client(Rc::clone(&self.0))
    }

    /// The call `name` given `args`, its arguments as JSON, and `data`, the content
    /// `write_file` writes: a promise of its answer's bytes.
    pub fn call(&self, name: String, args: Vec<u8>, data: Vec<u8>) -> Promise {
        let shared = Rc::clone(&self.0);
        future_to_promise(async move {
            let client = Arc::clone(&shared.client);
            match shared.run(client.call(&name, &args, &data)).await {
                Ok(answer) => Ok(Uint8Array::from(&answer[..]).into()),
                Err(error) => Err(refusal(error)),
            }
        })
    }

    /// The call `name` that answers item by item, given `args` as `call` is.
    #[wasm_bindgen(js_name = callStream)]
    pub fn call_stream(&self, name: &str, args: &[u8]) -> Items {
        let items = Arc::clone(&self.0.client)
            .call_stream(name, args)
            .boxed_local();
        let held = Rc::new(RefCell::new(Some(items)));
        let mut all = self.0.items.borrow_mut();
        all.retain(|items| items.strong_count() > 0);
        all.push(Rc::downgrade(&held));
        Items {
            shared: Rc::clone(&self.0),
            held,
        }
    }

    /// Let go of this hold. The last ends the client, as virtx-node's does: each call still
    /// waiting is refused, and each call's items end, their fetches with them. A promise that
    /// settles once it has.
    pub fn close(self) -> Promise {
        future_to_promise(async move {
            let holds = self.0.holds.get() - 1;
            self.0.holds.set(holds);
            if holds == 0 {
                self.0.end();
                if let Some(shared) = Rc::into_inner(self.0)
                    && let Some(client) = Arc::into_inner(shared.client)
                {
                    client.close().await;
                }
            }
            Ok(JsValue::UNDEFINED)
        })
    }
}

/// The items of a call that answers item by item, taken one `next` at a time.
#[wasm_bindgen]
pub struct Items {
    shared: Rc<Shared>,
    held: Rc<Slot>,
}

#[wasm_bindgen]
impl Items {
    /// A promise of the next item, as JSON text, or of `undefined` once there are no more; or
    /// refused with why it failed, after which there are none: once the client has ended, that
    /// it ended. One at a time: a `next` while another waits is refused.
    pub fn next(&self) -> Promise {
        let (shared, held) = (Rc::clone(&self.shared), Rc::clone(&self.held));
        future_to_promise(async move {
            let taken = held.borrow_mut().take();
            let Some(mut items) = taken else {
                let why = match shared.waiting.borrow().is_none() {
                    true => ended(),
                    false => Error::Client("a next is waiting already".into()),
                };
                return Err(refusal(why));
            };
            let item = shared.run(async { Ok(items.next().await) }).await;
            if item.is_ok() && shared.waiting.borrow().is_some() {
                *held.borrow_mut() = Some(items);
            }
            match item {
                Ok(None) => Ok(JsValue::UNDEFINED),
                Ok(Some(Ok(item))) => Ok(JsValue::from_str(&item.to_string())),
                Ok(Some(Err(error))) | Err(error) => Err(refusal(error)),
            }
        })
    }
}
