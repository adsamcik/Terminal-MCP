use std::future::Future;

use rmcp::{
    model::{ClientRequest, ErrorCode, ErrorData, JsonRpcMessage},
    service::{RoleServer, RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};

/// Keeps legacy rmcp servers alive when a client probes before `initialize`.
pub(crate) struct ProbeTolerantTransport<T> {
    inner: T,
    initialized: bool,
}

impl<T> ProbeTolerantTransport<T> {
    pub(crate) fn new(inner: T) -> Self {
        Self {
            inner,
            initialized: false,
        }
    }
}

impl<T> Transport<RoleServer> for ProbeTolerantTransport<T>
where
    T: Transport<RoleServer>,
{
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.inner.send(item)
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        loop {
            let message = self.inner.receive().await?;
            if self.initialized {
                return Some(message);
            }

            let JsonRpcMessage::Request(request) = &message else {
                tracing::warn!("Ignoring non-request message before initialize");
                continue;
            };

            match &request.request {
                ClientRequest::InitializeRequest(_) => {
                    self.initialized = true;
                    return Some(message);
                }
                ClientRequest::PingRequest(_) => return Some(message),
                unsupported => {
                    let method = unsupported.method();
                    if method == "initialize" {
                        return Some(message);
                    }
                    tracing::warn!(
                        method,
                        "Rejecting pre-initialize request and awaiting initialize"
                    );
                    let error = ErrorData::new(
                        ErrorCode::METHOD_NOT_FOUND,
                        format!("{method} is not supported before initialize"),
                        None,
                    );
                    let id = request.id.clone();
                    if self
                        .inner
                        .send(JsonRpcMessage::error(error, id.into()))
                        .await
                        .is_err()
                    {
                        return None;
                    }
                }
            }
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.inner.close()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use rmcp::model::{
        ClientCapabilities, ClientJsonRpcMessage, ClientNotification, CustomNotification,
        CustomRequest, Implementation, InitializeRequest, InitializeRequestParams, NumberOrString,
        ServerJsonRpcMessage,
    };

    use super::*;

    #[derive(Default)]
    struct MockTransport {
        incoming: VecDeque<ClientJsonRpcMessage>,
        sent: Vec<ServerJsonRpcMessage>,
    }

    impl Transport<RoleServer> for MockTransport {
        type Error = std::io::Error;

        fn send(
            &mut self,
            item: ServerJsonRpcMessage,
        ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
            self.sent.push(item);
            async { Ok(()) }
        }

        fn receive(&mut self) -> impl Future<Output = Option<ClientJsonRpcMessage>> + Send {
            let next = self.incoming.pop_front();
            async move { next }
        }

        async fn close(&mut self) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    fn custom_request(id: i64, method: &str) -> ClientJsonRpcMessage {
        ClientJsonRpcMessage::request(
            ClientRequest::CustomRequest(CustomRequest::new(method, Some(serde_json::json!({})))),
            NumberOrString::Number(id),
        )
    }

    fn initialize_request(id: i64) -> ClientJsonRpcMessage {
        ClientJsonRpcMessage::request(
            ClientRequest::InitializeRequest(InitializeRequest::new(InitializeRequestParams::new(
                ClientCapabilities::default(),
                Implementation::new("probe", "1"),
            ))),
            NumberOrString::Number(id),
        )
    }

    fn custom_notification(method: &str) -> ClientJsonRpcMessage {
        ClientJsonRpcMessage::notification(ClientNotification::CustomNotification(
            CustomNotification::new(method, None),
        ))
    }

    #[tokio::test]
    async fn rejects_probe_ignores_notification_and_forwards_fallback_initialize() {
        let inner = MockTransport {
            incoming: VecDeque::from(vec![
                custom_request(1, "server/discover"),
                custom_notification("notifications/cancelled"),
                initialize_request(2),
            ]),
            sent: Vec::new(),
        };
        let mut transport = ProbeTolerantTransport::new(inner);

        let received = transport.receive().await;
        assert!(matches!(
            received,
            Some(JsonRpcMessage::Request(request))
                if matches!(request.request, ClientRequest::InitializeRequest(_))
        ));

        let Some(JsonRpcMessage::Error(response)) = transport.inner.sent.first() else {
            panic!("expected a method-not-found response");
        };
        assert_eq!(
            serde_json::to_value(&response.id).expect("response id should serialize"),
            serde_json::json!(1)
        );
        assert_eq!(response.error.code, ErrorCode::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn forwards_malformed_initialize_for_fail_fast_diagnostics() {
        let mut transport = ProbeTolerantTransport::new(MockTransport {
            incoming: VecDeque::from(vec![custom_request(1, "initialize")]),
            sent: Vec::new(),
        });

        let received = transport.receive().await;
        assert!(matches!(
            received,
            Some(JsonRpcMessage::Request(request))
                if matches!(request.request, ClientRequest::CustomRequest(_))
        ));
        assert!(transport.inner.sent.is_empty());
    }
}
