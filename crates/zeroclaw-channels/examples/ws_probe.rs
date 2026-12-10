use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

#[tokio::main]
async fn main() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let msg = socket.next().await.unwrap();
        println!("server got: {msg:?}");
        socket
            .send(Message::Text("ok".into()))
            .await
            .unwrap();
        let _ = socket.next().await;
    });
    let result = tokio_tungstenite::connect_async(format!("ws://{addr}")).await;
    println!("connect ok: {}", result.is_ok());
    if let Ok((mut socket, _)) = result {
        socket
            .send(Message::Text("ping".into()))
            .await
            .unwrap();
        let reply = socket.next().await;
        println!("reply: {reply:?}");
    }
    server.await.unwrap();
}
