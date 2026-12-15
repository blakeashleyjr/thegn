use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[test]
fn bridge_relays_the_response_after_a_client_half_close() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "cat >/dev/null; printf reply".to_string(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            crate::forward::bridge_conn(socket, &argv).await
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        client.write_all(b"request").await.unwrap();
        client.shutdown().await.unwrap();
        let mut reply = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut reply))
            .await
            .expect("bridge must close the connection once the child exits")
            .unwrap();
        assert_eq!(reply, b"reply");
        server.await.unwrap().unwrap();
    });
}

#[test]
fn bridge_cleans_up_when_client_copy_fails() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let argv = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "exec 0<&-; exec sleep 2".to_string(),
        ];
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            crate::forward::bridge_conn(socket, &argv).await
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        client.write_all(b"request").await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("a failed client-to-child copy must not wait for child stdout")
            .unwrap();
        assert!(result.is_err());
    });
}
