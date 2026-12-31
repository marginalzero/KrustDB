//! Connections: the event loop, request dispatch through the connection
//! handlers, and calls to other processes.
//!
//! While this process waits for the response to a sync call, it serves any
//! request that arrives on that same connection, each with the context of
//! that connection. Events for other connections wait until the call ends.
use super::{Callback, Database, Origin, RequestContext, domain, text_of, type_error};
use crate::{
    Column, Value,
    error::{ErrorKind, QError},
    ipc::{Event, Hub},
};

impl Database {
    /// Attach local wait counters before serving clients. Keep a clone of
    /// the Arc to read the counters on another thread. None disables collection.
    pub fn set_flush_metrics(&mut self, metrics: Option<std::sync::Arc<crate::ipc::FlushMetrics>>) {
        self.hub.flush_metrics = metrics;
    }

    /// Configure the maximum ordinary and expanded q IPC frame before opening connections.
    pub fn set_ipc_frame_limit(&mut self, bytes: usize) -> std::io::Result<()> {
        if !(64..(1u64 << 40)).contains(&(bytes as u64)) {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "IPC frame limit must be at least 64 and below 2^40 bytes"));
        }
        self.hub.max_frame = bytes;
        Ok(())
    }

    pub(crate) fn hub(&self) -> &Hub {
        &self.hub
    }

    /// Serve connection events until the process ends.
    pub fn run(&mut self) {
        loop {
            if let Err(e) = self.poll_timer() {
                let _ = self.host.write(super::Stream::Stderr, format!("'.z.ts: {e}\n").as_bytes());
            }
            let wait = (self.timer_ms > 0).then(|| self.timer_due.saturating_sub(self.host.monotonic()));
            let wait = if self.poll_extension_descriptors() {
                let interval=std::time::Duration::from_millis(10);
                Some(wait.map_or(interval,|timer|timer.min(interval)))
            } else { wait };
            match self.hub.next_event(wait) {
                Ok(Some(event)) => self.dispatch(event),
                Ok(None) => continue,
                Err(()) => break,
            }
        }
    }

    /// Deliver ready native descriptor callbacks on the evaluator thread.
    /// Hosts driving their own event loop can call this on each iteration.
    pub fn poll_extension_descriptors(&self) -> bool {
        let mut active = false;
        for function in self.extensions.values() {
            if let Value::Native(f)=function { active |= f.poll_descriptors(); }
        }
        active
    }

    /// Run one due timer on the engine thread. Missed intervals coalesce.
    pub fn poll_timer(&mut self) -> Result<(), QError> {
        if self.profiling() { self.poll_profiler(); }
        if self.timer_ms <= 0 { return Ok(()); }
        let now = self.host.monotonic();
        if now < self.timer_due { return Ok(()); }
        self.timer_due = now.saturating_add(std::time::Duration::from_millis(self.timer_ms as u64));
        let Some(handler) = self.globals.get(".z.ts").cloned() else { return Ok(()); };
        /*
         * A server timer can invoke a handler installed by an IPC client.
         * Apply the server file policy, with handle zero for the timer.
         */
        let mut context = RequestContext::remote(0,self.host.user(),None);
        context.callback = Some(Callback::Timer);
        let mut session = self.console_session();
        self.with_context(context, |db| db.request(&mut session, || None, |db, session| {
            let time = db.lookup(session,".z.P")?;
            db.apply_value(session,&handler,vec![time])
        })).map(|_| ())
    }

    fn dispatch(&mut self, event: Event) {
        if let Event::Message { handle, kind: 1 | 2, .. } = &event
            && let Some(queue) = self.deferred_replies.get_mut(handle)
        {
            // The original event retains its per-peer memory reservation.
            queue.push_back(event);
            return;
        }
        match event {
            Event::Connected{..} => {}
            Event::HttpAuthorize { handle, input, peer, answer } => {
                use crate::ipc::HttpAuth;
                let decision = if let Some(handler) = self.globals.get(".z.ac").cloned() {
                    let old = std::mem::replace(&mut self.callback_tls, peer.tls.map(|status| (handle, status)));
                    let context = RequestContext { origin: Origin::Ipc, handle, user: String::new(),
                        peer: peer.address, callback: Some(Callback::Open) };
                    let result = self.with_context(context, |db| db.apply_value(&mut db.initial_session(), &handler, vec![input]));
                    self.callback_tls = old;
                    result.map_or(HttpAuth::Denied, HttpAuth::from_value)
                } else { HttpAuth::Basic };
                let _ = answer.send(decision);
            }
            Event::Authorize{handle,user,password,peer,answer} => {
                let old = std::mem::replace(&mut self.callback_tls, peer.tls.map(|status| (handle,status)));
                let allowed = self.password_file.as_ref().is_none_or(|file| file.accepts(&user, &password))
                    && self.globals.get(".z.pw").cloned().is_none_or(|f|{
                    let ctx=RequestContext{origin:Origin::Ipc,handle,user:String::from_utf8_lossy(&user).into_owned(),peer:peer.address,callback:Some(Callback::Open)};
                    let args=vec![Value::Symbol(crate::Sym::from_bytes(&user)),Value::Vector(crate::Column::Chars(password.into()))];
                    matches!(self.with_context(ctx,|db|db.apply_value(&mut db.initial_session(),&f,args)),Ok(Value::Bool(true)))
                });
                self.callback_tls = old;
                let _=answer.send(allowed);
            }
            Event::Opened { handle, link } => {
                let hook=if link.websocket {".z.wo"} else {".z.po"};
                self.hub.register(handle, link);
                self.sessions.insert(handle, self.initial_session());
                let context = self.connection_context(handle, Callback::Open);
                self.notify(context, hook);
            }
            Event::Message { handle, kind, body, .. } => {
                let sync = kind != 0;
                self.active_replies.push((handle,false));
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.serve(handle, sync, body)))
                    .unwrap_or_else(|_| {
                        self.recover_from_panic();
                        Err(QError::with_text(ErrorKind::Other, "panic"))
                    });
                let (_, deferred) = self.active_replies.pop().expect("active IPC call");
                if sync && !deferred { let _ = self.hub.respond(handle,&answer); }
            }
            Event::Web { handle, hook, input, result } => {
                let answer=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let handler = self.globals.get(hook).cloned()
                        .or_else(|| super::ops::markup::binding(hook))
                        .ok_or_else(|| QError::name(hook))?;
                    let ctx=self.connection_context(handle,Callback::Sync);
                    let mut session=self.sessions.remove(&handle).unwrap_or_else(|| self.initial_session());
                    let answer=self.with_context(ctx,|db| db.request(&mut session,||None,|db,s|db.apply_value(s,&handler,vec![input])));
                    if self.hub.link(handle).is_some() {self.sessions.insert(handle,session);}
                    answer
                })).unwrap_or_else(|_|{self.recover_from_panic();Err(QError::from_text("panic"))});
                if let Err(error) = &answer { self.report_client_error(error, None); }
                let _=result.send(answer.map_err(|e|e.to_string()));
            }
            // A response that no call is waiting for.
            Event::Closed { handle } => self.closed(handle),
        }
    }

    fn report_client_error(&mut self, error: &QError, source: Option<&Value>) {
        if self.client_error_mode == 0 { return; }
        let mut trace = format!("'{}\n", error.text());
        for (i, (lambda, pos)) in error.calls.iter().enumerate() {
            trace.push_str(&super::trace_line(error.calls.len() - i, lambda.source(), *pos));
            trace.push('\n');
        }
        if let Some(Value::Vector(crate::Column::Chars(bytes))) = source {
            trace.push_str(&super::trace_line(0, &String::from_utf8_lossy(bytes), error.position().unwrap_or(0)));
            trace.push('\n');
        }
        let _ = self.host.write(crate::Stream::Stderr, trace.as_bytes());
        if self.client_error_mode == 1 { self.host.pause_client_error(trace.as_bytes()); }
    }

    /// Reset what an interrupted request left behind. Changes it logged
    /// nothing for are undone.
    fn recover_from_panic(&mut self) {
        self.frames.clear();
        self.contexts.clear();
        self.execution_deadline = None;
        self.tracing = false;
        self.evaluating.clear();
        self.depth = 0;
        if let Some(journal) = self.journal.take() {
            self.rollback(journal);
        }
    }

    /// Forget a connection its peer closed, then run `.z.pc`.
    fn closed(&mut self, handle: i32) {
        self.deferred_replies.remove(&handle);
        let context = self.connection_context(handle, Callback::Close);
        if let Some(link)=self.hub.remove(handle) {
            self.sessions.remove(&handle);
            let old = std::mem::replace(&mut self.callback_tls, link.peer.tls.map(|s| (handle,s)));
            self.notify(context, if link.websocket {".z.wc"} else {".z.pc"});
            self.callback_tls = old;
        }
    }

    fn connection_context(&self, handle: i32, callback: Callback) -> RequestContext {
        let link = self.hub.link(handle);
        RequestContext {
            origin: Origin::Ipc,
            handle,
            user: link.map(|l| l.user.clone()).unwrap_or_default(),
            peer: link.and_then(|l| l.peer.address),
            callback: Some(callback),
        }
    }

    /// Run an open or close handler with the connection's handle. Its result
    /// and errors are discarded, and it is not logged.
    fn notify(&mut self, context: RequestContext, name: &str) {
        let Some(handler) = self.globals.get(name).cloned() else { return };
        let handle = context.handle;
        let mut session = self.initial_session();
        self.depth += 1;
        let _ = self.with_context(context, |db| db.apply_value(&mut session, &handler, vec![Value::Int(handle)]));
        self.depth -= 1;
    }

    /// Evaluate one request from a connection: through `.z.pg` (sync) or
    /// `.z.ps` (async) when assigned, otherwise as `value` would. Only a
    /// message evaluated directly can be logged as itself: replaying it
    /// would bypass a handler, so a handler's changes must fit a commit
    /// record.
    fn serve(&mut self, handle: i32, sync: bool, body: Result<Value, String>) -> Result<Value, QError> {
        let message = body.map_err(|text| QError::from_text(&text))?;
        let source = (self.client_error_mode != 0).then(|| message.clone());
        let context = self.connection_context(handle, if sync { Callback::Sync } else { Callback::Async });
        let handler = self.globals.get(if sync { ".z.pg" } else { ".z.ps" }).cloned();
        let mut session = self.sessions.remove(&handle).unwrap_or_else(|| self.initial_session());
        let namespace = session.namespace.clone();
        let record = (self.log.is_some() && handler.is_none()).then(|| message.clone());
        let result = self.with_context(context, |db| {
            db.request(&mut session, || record, |db, session| match handler {
                Some(handler) => db.apply_value(session, &handler, vec![message]),
                None if matches!(message, Value::Char(_) | Value::Vector(Column::Chars(_))) => {
                    let source = text_of(&message)?;
                    db.evaluate_source(session, &source, None, true)
                }
                None => db.value_of(session, message),
            })
        });
        if let Err(error) = &result { self.report_client_error(error, source.as_ref()); }
        if self.hub.link(handle).is_some() {
            // A client changes namespace for the duration of this message.
            session.namespace = namespace;
            self.sessions.insert(handle, session);
        }
        result
    }

    pub(super) fn defer_reply(&mut self, request: &Value) -> Result<Value,QError> {
        if matches!(request,Value::Unit) {
            let context=self.context();
            let Some((handle,deferred))=self.active_replies.last_mut() else { return Err(domain()); };
            if context.callback != Some(Callback::Sync) || context.handle != *handle || *deferred {
                return Err(domain());
            }
            self.deferred_replies.entry(*handle).or_default();
            *deferred=true;
        } else {
            let Value::List(items)=request else {return Err(type_error());};
            let [Value::Int(handle),Value::Bool(is_error),value]=items.as_ref() else {return Err(type_error());};
            if self.hub.link(*handle).is_none() {return Err(domain());}
            if !self.deferred_replies.contains_key(handle) {
                return Err(QError::from_text(&format!("Handle {handle} was not expecting a response msg")));
            }
            let answer=if *is_error {
                let text=match value {
                    Value::Symbol(s)=>s.to_string(),
                    Value::Vector(crate::Column::Chars(bytes))=>String::from_utf8_lossy(bytes).into_owned(),
                    Value::Char(c)=>String::from_utf8_lossy(&[*c]).into_owned(),
                    _=>return Err(type_error()),
                };
                Err(QError::from_text(&text))
            } else {Ok(value.clone())};
            self.hub.respond(*handle,&answer).map_err(|e|QError::os(&e))?;
            let waiting=self.deferred_replies.remove(handle).expect("pending response");
            self.hub.resume_requests(waiting);
        }
        Ok(Value::Unit)
    }

    /// Send `message` on a connection: sync waits for the response, async
    /// returns at once.
    pub(super) fn call(&mut self, handle: i32, message: Value, sync: bool) -> Result<Value, QError> {
        let link = self.hub.link(handle).ok_or_else(|| {
            if !self.hub.was_allocated(handle)
                && matches!(message, Value::Char(_) | Value::Byte(_) | Value::Vector(crate::Column::Chars(_) | crate::Column::Bytes(_))) {
                QError::with_text(ErrorKind::Domain, format!("Cannot write to handle {handle}. OS reports: Bad file descriptor"))
            } else { domain() }
        })?;
        if !sync && message == Value::Unit {
            self.hub.flush(link, crate::ipc::flush_deadline()).map_err(|e| QError::os(&e))?;
            return Ok(Value::Unit);
        }
        if link.websocket {
            if sync {return Err(domain());}
            self.hub.send_websocket(handle,&message).map_err(|e|QError::os(&e))?;
            return Ok(Value::Unit);
        }
        self.hub.send_value(handle, u8::from(sync), &message)?;
        if !sync {
            return Ok(Value::Unit);
        }
        loop {
            let Some(event) = self.hub.wait_for(handle, self.execution_deadline) else {
                // A late reply cannot be matched to a later call on this stream.
                self.closed(handle);
                return Err(QError::from_text("stop"));
            };
            match event {
                Event::Message { kind: 2, body, .. } => return body.map_err(|text| QError::from_text(&text)),
                event @ Event::Message { .. } => self.dispatch(event),
                Event::Closed { .. } => {
                    self.closed(handle);
                    return Err(QError::with_text(ErrorKind::Os, "close"));
                }
                event @ Event::Web {..} => self.dispatch(event),
                e @ (Event::Authorize { .. } | Event::HttpAuthorize { .. }) => self.dispatch(e),
                Event::Connected{..}=>unreachable!("established connection"),
                Event::Opened { .. } => unreachable!("an opened connection has a new handle"),
            }
        }
    }

    /// `hopen`: a port, or `:host:port[:user[:password]]`.
    pub(super) fn hopen(&mut self, target: &Value) -> Result<Value, QError> {
        let (target, deadline) = match target {
            Value::List(pair) if pair.len()==2 => {
                let ms = crate::ops::as_long(&pair[1]).and_then(|v|u64::try_from(v).ok()).ok_or_else(domain)?;
                (&pair[0], std::time::Duration::from_millis(ms.max(1)))
            }
            _ => (target, std::time::Duration::from_secs(10)),
        };
        let (host, port, credentials, secure) = match target {
            Value::Long(_) | Value::Int(_) => ("localhost".to_owned(), crate::ops::as_long(target).unwrap(), None, false),
            Value::Symbol(_) | Value::Vector(crate::Column::Chars(_)) => {
                let address = match target {
                    Value::Symbol(s) => s.to_str_lossy().into_owned(),
                    v => super::text_of(v)?,
                };
                let address = address.strip_prefix(':').ok_or_else(type_error)?;
                let secure = address.starts_with("tcps://");
                let address = address.strip_prefix("tcps://").unwrap_or(address);
                let (host, rest) = if let Some(v6) = address.strip_prefix('[') {
                    v6.split_once("]:").ok_or_else(domain)?
                } else {address.split_once(':').ok_or_else(domain)?};
                let (port, credentials) = rest.split_once(':').map_or((rest,None),|(p,c)|(p,Some(c.to_owned())));
                ((if host.is_empty() {"localhost"} else {host}).to_owned(), port.parse().map_err(|_|domain())?, credentials, secure)
            }
            _ => return Err(type_error()),
        };
        let port = u16::try_from(port).map_err(|_| domain())?;
        let credentials = credentials.unwrap_or_else(|| self.host.user());
        self.open_connection(&host, port, Some(&credentials), secure, deadline)
            .map(Value::Int).map_err(|e| super::check_deadline(self.execution_deadline).err()
                .unwrap_or_else(|| {
                    let message = if e.kind() == std::io::ErrorKind::ConnectionRefused {
                        "hop. OS reports: Connection refused".to_owned()
                    } else if e.raw_os_error().is_some() {
                        format!("hop. OS reports: {}", crate::fs::os_message(&e))
                    } else { format!("hop. {e}") };
                    QError::with_text(ErrorKind::Os, message)
                }))
    }

    /// Connect without parsing q source. Credentials are data, including
    /// spaces and colons in the password.
    pub fn open_connection(&mut self, host: &str, port: u16, credentials: Option<&str>, secure: bool,
        deadline: std::time::Duration) -> std::io::Result<i32> {
        let local_user;
        let credentials = match credentials {
            Some(data) => data,
            None => {local_user = self.host.user(); &local_user}
        };
        let handle = self.hub.connect(host, port, credentials, secure, deadline)?;
        loop {
            let event = self.hub.wait_for(handle, self.execution_deadline)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::TimedOut))?;
            match event {
                Event::Connected{result,..}=>{
                    let (socket,user,capability,peer)=result?;
                    self.hub.finish_connect(handle,socket,user,capability,peer)?;
                    break;
                }
                event=>self.dispatch(event),
            }
        }
        self.sessions.insert(handle, self.initial_session());
        Ok(handle)
    }

    pub(super) fn hclose(&mut self, handle: &Value) -> Result<Value, QError> {
        let handle = match handle {
            Value::Int(h) => *h,
            Value::Long(h) => i32::try_from(*h).map_err(|_| domain())?,
            _ => return Err(type_error()),
        };
        if handle <= 0 { return Err(domain()); }
        self.hub.remove(handle).ok_or_else(|| QError::with_text(ErrorKind::Os, "close. OS reports: Bad file descriptor"))?;
        self.sessions.remove(&handle);
        self.deferred_replies.remove(&handle);
        Ok(Value::Unit)
    }
}
