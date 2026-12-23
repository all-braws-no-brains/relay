use std::{error::Error, net::SocketAddr};

use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpStream,
    sync::oneshot,
};

use relay::{
    protocol::{read_server_frame, write_client_frame, ClientFrame, ServerFrame},
    RelayServer,
};

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("server") => {
            let addr = args.get(2).map(String::as_str).unwrap_or("127.0.0.1:8082");
            let server = RelayServer::bind(addr).await?;
            println!("Relay listening on {}", server.local_addr()?);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let mut server_task = tokio::spawn(server.serve(shutdown_rx));
            tokio::select! {
                result = &mut server_task => result??,
                signal = tokio::signal::ctrl_c() => {
                    signal?;
                    let _ = shutdown_tx.send(());
                    server_task.await??;
                }
            }
        }
        Some("client") if args.len() >= 4 => {
            let addr: SocketAddr = args[2].parse()?;
            run_client(addr, &args[3]).await?;
        }
        _ => {
            eprintln!("Usage:");
            eprintln!("  relay server [127.0.0.1:8082]");
            eprintln!("  relay client <address> <peer-id>");
            eprintln!("Client stdin: <target-peer-id> <message>, or /broadcast <message>");
            std::process::exit(2);
        }
    }
    Ok(())
}

async fn run_client(addr: SocketAddr, peer_id: &str) -> Result<(), Box<dyn Error>> {
    let stream = TcpStream::connect(addr).await?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    write_client_frame(
        &mut write_half,
        &ClientFrame::Register {
            peer_id: peer_id.to_owned(),
        },
    )
    .await?;
    match read_server_frame(&mut reader).await? {
        Some(ServerFrame::Registered { peer_id }) => println!("Registered as {peer_id}"),
        Some(ServerFrame::Error { message }) => return Err(message.into()),
        other => return Err(format!("unexpected registration response: {other:?}").into()),
    }

    let stdin = tokio::io::stdin();
    let mut lines = BufReader::new(stdin).lines();
    println!("Enter '<peer-id> <message>' or '/broadcast <message>'. Ctrl-C to quit.");

    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                let (target, payload) = line.split_once(' ').unwrap_or((&line, ""));
                let frame = if target == "/broadcast" {
                    ClientFrame::Broadcast { payload: payload.to_owned() }
                } else {
                    ClientFrame::Send { to: target.to_owned(), payload: payload.to_owned() }
                };
                write_client_frame(&mut write_half, &frame).await?;
            }
            frame = read_server_frame(&mut reader) => {
                match frame? {
                    Some(ServerFrame::Message { from, payload }) => println!("[{from}] {payload}"),
                    Some(ServerFrame::Error { message }) => eprintln!("relay error: {message}"),
                    Some(ServerFrame::Pong) => println!("pong"),
                    Some(ServerFrame::Registered { .. }) => {}
                    None => break,
                }
            }
            signal = tokio::signal::ctrl_c() => {
                signal?;
                break;
            }
        }
    }
    Ok(())
}
