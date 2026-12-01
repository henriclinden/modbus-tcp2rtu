use clap::Parser;
use crc::{CRC_16_MODBUS, Crc};
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Mutex, Semaphore},
    time::{Instant, timeout, timeout_at},
};
use tokio_serial::{DataBits, FlowControl, Parity, SerialStream, StopBits};
use tracing::{debug, error, info, warn};

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_PDU_LEN: usize = 253;
const MAX_RTU_FRAME_LEN: usize = 256;
const CRC: Crc<u16> = Crc::<u16>::new(&CRC_16_MODBUS);

#[derive(Parser, Debug)]
#[command(version, about = "Modbus TCP to RTU Bridge")]
struct Args {
    /// TCP address to bind the Modbus TCP server to
    #[arg(short, long, default_value = "0.0.0.0:5020")]
    tcp_bind: SocketAddr,

    /// Serial port device path
    #[arg(short, long, default_value = "/dev/ttyUSB0")]
    serial_port: String,

    /// Baud rate for the serial port
    #[arg(short, long, default_value_t = 9600)]
    baud_rate: u32,

    /// Debug messages
    #[arg(short, long, default_value_t = true)]
    verbose: bool,
}

fn frame_gap(baud_rate: u32) -> Duration {
    if baud_rate > 19_200 {
        Duration::from_micros(1_750)
    } else {
        // 3.5 characters, using the standard 11-bit character time.
        Duration::from_nanos(38_500_000_000_u64.div_ceil(u64::from(baud_rate)))
    }
}

fn valid_request_pdu(pdu: &[u8]) -> bool {
    let Some(&function) = pdu.first() else {
        return false;
    };
    match function {
        0 | 0x80..=0xff => false,
        0x01..=0x06 => pdu.len() == 5,
        0x07 | 0x0b | 0x0c | 0x11 => pdu.len() == 1,
        0x0f | 0x10 => {
            if pdu.len() < 6 {
                return false;
            }
            let quantity = usize::from(u16::from_be_bytes([pdu[3], pdu[4]]));
            let bytes = usize::from(pdu[5]);
            let expected = if function == 0x0f {
                quantity.div_ceil(8)
            } else {
                quantity * 2
            };
            pdu.len() == 6 + bytes && bytes == expected
        }
        0x16 => pdu.len() == 7,
        0x17 => {
            if pdu.len() < 10 {
                return false;
            }
            let quantity = usize::from(u16::from_be_bytes([pdu[7], pdu[8]]));
            let bytes = usize::from(pdu[9]);
            pdu.len() == 10 + bytes && bytes == quantity * 2
        }
        0x18 => pdu.len() == 3,
        _ => true,
    }
}

fn valid_response_pdu(request: &[u8], response: &[u8]) -> bool {
    let Some(&function) = response.first() else {
        return false;
    };
    if function == request[0] | 0x80 {
        return response.len() == 2;
    }
    if function != request[0] {
        return false;
    }
    match function {
        0x01..=0x04 | 0x17 => {
            let quantity = usize::from(u16::from_be_bytes([request[3], request[4]]));
            let expected = if function <= 0x02 {
                quantity.div_ceil(8)
            } else {
                quantity * 2
            };
            response.len() == 2 + expected && usize::from(response[1]) == expected
        }
        0x05 | 0x06 | 0x16 => response == request,
        0x0f | 0x10 => response.len() == 5 && response[1..] == request[1..5],
        0x07 => response.len() == 2,
        0x0b => response.len() == 5,
        0x0c | 0x11 => response.len() >= 2 && response.len() == 2 + usize::from(response[1]),
        _ => true,
    }
}

async fn discard_until_idle<S: AsyncRead + Unpin>(serial: &mut S, gap: Duration) -> io::Result<()> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut buffer = [0; MAX_RTU_FRAME_LEN];
    loop {
        let idle_deadline = Instant::now() + gap;
        if idle_deadline > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "serial line is busy",
            ));
        }
        match timeout_at(idle_deadline, serial.read(&mut buffer)).await {
            Err(_) => return Ok(()),
            Ok(Ok(0)) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(Ok(_)) => warn!("Discarding unexpected serial data"),
            Ok(Err(error)) => return Err(error),
        }
    }
}

async fn read_rtu_response<S: AsyncRead + Unpin>(
    serial: &mut S,
    unit: u8,
    request: &[u8],
    gap: Duration,
) -> io::Result<Option<Vec<u8>>> {
    let deadline = Instant::now() + RESPONSE_TIMEOUT;
    let mut frame = Vec::with_capacity(MAX_RTU_FRAME_LEN);
    let mut buffer = [0; MAX_RTU_FRAME_LEN];
    let mut frame_end = None;
    let mut oversized = false;

    loop {
        let until = frame_end.unwrap_or(deadline).min(deadline);
        match timeout_at(until, serial.read(&mut buffer)).await {
            Ok(Ok(0)) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(n)) => {
                if frame.len() + n > MAX_RTU_FRAME_LEN {
                    oversized = true;
                } else if !oversized {
                    frame.extend_from_slice(&buffer[..n]);
                }
                frame_end = Some(Instant::now() + gap);
            }
            Err(_) if frame_end.is_some_and(|end| end <= deadline) => {
                let valid = !oversized
                    && frame.len() >= 4
                    && frame[0] == unit
                    && valid_response_pdu(request, &frame[1..frame.len() - 2])
                    && CRC.checksum(&frame[..frame.len() - 2])
                        == u16::from_le_bytes([frame[frame.len() - 2], frame[frame.len() - 1]]);
                if valid {
                    return Ok(Some(frame[1..frame.len() - 2].to_vec()));
                }
                warn!("Ignoring invalid or unrelated RTU response");
                frame.clear();
                oversized = false;
                frame_end = None;
            }
            Err(_) => return Ok(None),
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
    }
}

async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(
    serial: &mut S,
    unit: u8,
    pdu: &[u8],
    gap: Duration,
) -> io::Result<Option<Vec<u8>>> {
    discard_until_idle(serial, gap).await?;
    let mut frame = Vec::with_capacity(pdu.len() + 3);
    frame.push(unit);
    frame.extend_from_slice(pdu);
    frame.extend_from_slice(&CRC.checksum(&frame).to_le_bytes());
    timeout(RESPONSE_TIMEOUT, async {
        serial.write_all(&frame).await?;
        serial.flush().await
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "serial write timed out"))??;
    read_rtu_response(serial, unit, pdu, gap).await
}

async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut tcp: TcpStream,
    serial: Arc<Mutex<S>>,
    gap: Duration,
) -> io::Result<()> {
    loop {
        let mut header = [0; 7];
        if tcp.read(&mut header[..1]).await? == 0 {
            return Ok(());
        }
        tcp.read_exact(&mut header[1..]).await?;
        let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
        if header[2..4] != [0, 0] || !(2..=MAX_PDU_LEN + 1).contains(&length) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid MBAP header",
            ));
        }
        let mut pdu = vec![0; length - 1];
        tcp.read_exact(&mut pdu).await?;
        if pdu[0] == 0 || pdu[0] >= 0x80 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid function code",
            ));
        }
        debug!("TCP unit {} request {:02x?}", header[6], pdu);
        let response = if !valid_request_pdu(&pdu) {
            vec![pdu[0] | 0x80, 0x03]
        } else if !(1..=247).contains(&header[6]) {
            warn!("Rejecting unsupported RTU unit ID {}", header[6]);
            vec![pdu[0] | 0x80, 0x0a]
        } else {
            match exchange(&mut *serial.lock().await, header[6], &pdu, gap).await {
                Ok(Some(response)) => response,
                Ok(None) => {
                    warn!("RTU unit {} did not respond", header[6]);
                    vec![pdu[0] | 0x80, 0x0b]
                }
                Err(error) => {
                    error!("Serial communication failed: {error}");
                    vec![pdu[0] | 0x80, 0x0a]
                }
            }
        };
        let length = u16::try_from(response.len() + 1)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "response too long"))?;
        header[4..6].copy_from_slice(&length.to_be_bytes());
        tcp.write_all(&header).await?;
        tcp.write_all(&response).await?;
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    listener: TcpListener,
    serial: S,
    gap: Duration,
) -> io::Result<()> {
    let serial = Arc::new(Mutex::new(serial));
    let connection = Arc::new(Semaphore::new(1));
    loop {
        let (tcp, address) = listener.accept().await?;
        let Ok(permit) = connection.clone().try_acquire_owned() else {
            warn!("Rejecting additional TCP connection from {address}");
            drop(tcp);
            continue;
        };
        info!("Accepted TCP connection from {address}");
        let serial = serial.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(error) = handle_connection(tcp, serial, gap).await {
                warn!("TCP connection from {address} ended: {error}");
            }
            info!("TCP connection from {address} closed");
        });
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let filter = match std::env::var("RUST_LOG") {
        Ok(value) => tracing_subscriber::EnvFilter::try_new(value)?,
        Err(std::env::VarError::NotPresent) => tracing_subscriber::EnvFilter::new("info"),
        Err(error) => return Err(error.into()),
    };
    tracing_subscriber::fmt().with_env_filter(filter).init();
    let args = Args::parse();
    if args.baud_rate == 0 {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "baud rate must be nonzero").into(),
        );
    }

    info!("Starting Modbus TCP to RTU Bridge");
    info!("TCP Bind: {}", args.tcp_bind);
    info!("Serial Port: {}", args.serial_port);
    info!("Baud Rate: {}, 8n1, no flow", args.baud_rate);

    let builder = tokio_serial::new(&args.serial_port, args.baud_rate)
        .data_bits(DataBits::Eight)
        .stop_bits(StopBits::One)
        .parity(Parity::None)
        .flow_control(FlowControl::None);
    let port = SerialStream::open(&builder).map_err(|error| {
        error!("Failed to open serial port {}: {}", args.serial_port, error);
        error
    })?;
    info!("Serial port {} open", args.serial_port);

    let listener = TcpListener::bind(args.tcp_bind).await?;
    info!("Modbus TCP Server listening on {}", args.tcp_bind);
    serve(listener, port, frame_gap(args.baud_rate)).await?;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::future::{Ready, ready};
    use tokio::sync::mpsc;
    use tokio::task::JoinHandle;
    use tokio_modbus::{
        ExceptionCode, Request, Response, SlaveRequest,
        prelude::{Reader, Slave, tcp},
        server::{Service, rtu},
    };

    struct TestRtuService {
        requests: mpsc::UnboundedSender<(u8, Request<'static>)>,
    }

    impl Service for TestRtuService {
        type Request = SlaveRequest<'static>;
        type Response = Response;
        type Exception = ExceptionCode;
        type Future = Ready<Result<Self::Response, Self::Exception>>;

        fn call(&self, req: Self::Request) -> Self::Future {
            self.requests
                .send((req.slave, req.request.clone()))
                .unwrap();
            ready(match req.request {
                Request::ReadCoils(_, count) => {
                    let mut coils = vec![false; usize::from(count)];
                    if let Some(first) = coils.first_mut() {
                        *first = true;
                    }
                    Ok(Response::ReadCoils(coils))
                }
                _ => Err(ExceptionCode::IllegalFunction),
            })
        }
    }

    async fn start_gateway() -> (SocketAddr, SerialStream, JoinHandle<io::Result<()>>) {
        let (device, gateway) = SerialStream::pair().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(serve(listener, gateway, frame_gap(9600)));
        (address, device, task)
    }

    fn tcp_request(transaction: u16, unit: u8, pdu: &[u8]) -> Vec<u8> {
        let mut frame = transaction.to_be_bytes().to_vec();
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(&(u16::try_from(pdu.len()).unwrap() + 1).to_be_bytes());
        frame.push(unit);
        frame.extend_from_slice(pdu);
        frame
    }

    fn rtu_frame(unit: u8, pdu: &[u8]) -> Vec<u8> {
        let mut frame = vec![unit];
        frame.extend_from_slice(pdu);
        frame.extend_from_slice(&CRC.checksum(&frame).to_le_bytes());
        frame
    }

    async fn read_bytes<S: AsyncRead + Unpin>(stream: &mut S, len: usize) -> Vec<u8> {
        let mut data = vec![0; len];
        timeout(Duration::from_secs(2), stream.read_exact(&mut data))
            .await
            .unwrap()
            .unwrap();
        data
    }

    #[tokio::test]
    async fn modbus_client_and_rtu_server_exchange_requests() {
        let (address, device, gateway_task) = start_gateway().await;
        let (requests, mut received) = mpsc::unbounded_channel();
        let server_task =
            tokio::spawn(rtu::Server::new(device).serve_forever(TestRtuService { requests }));
        let mut client = tcp::connect_slave(address, Slave(42)).await.unwrap();

        let coils = timeout(Duration::from_secs(2), client.read_coils(10, 9))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            coils,
            [true, false, false, false, false, false, false, false, false]
        );
        let (unit, request) = received.recv().await.unwrap();
        assert_eq!(unit, 42);
        assert_eq!(request, Request::ReadCoils(10, 9));

        let response = timeout(Duration::from_secs(2), client.read_holding_registers(0, 1))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(response, Err(ExceptionCode::IllegalFunction));
        let (unit, request) = received.recv().await.unwrap();
        assert_eq!(unit, 42);
        assert_eq!(request, Request::ReadHoldingRegisters(0, 1));

        server_task.abort();
        gateway_task.abort();
    }

    #[tokio::test]
    async fn modbus_client_receives_gateway_timeout_exception() {
        let (address, mut device, gateway_task) = start_gateway().await;
        let mut client = tcp::connect_slave(address, Slave(1)).await.unwrap();
        let client_task = tokio::spawn(async move { client.read_coils(0, 1).await });
        assert_eq!(
            read_bytes(&mut device, 8).await,
            rtu_frame(1, &[1, 0, 0, 0, 1])
        );
        let response = timeout(Duration::from_secs(4), client_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response, Err(ExceptionCode::GatewayTargetDevice));
        gateway_task.abort();
    }

    #[tokio::test]
    async fn forwards_fragmented_requests_and_raw_responses() {
        let (address, mut device, task) = start_gateway().await;
        let mut client = TcpStream::connect(address).await.unwrap();
        let request = tcp_request(0x1234, 1, &[3, 0, 0, 0, 10]);
        client.write_all(&request[..8]).await.unwrap();
        let mut byte = [0];
        assert!(
            timeout(Duration::from_millis(30), device.read(&mut byte))
                .await
                .is_err()
        );
        client.write_all(&request[8..]).await.unwrap();
        assert_eq!(
            read_bytes(&mut device, 8).await,
            [1, 3, 0, 0, 0, 10, 0xc5, 0xcd]
        );

        let mut second_client = TcpStream::connect(address).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), second_client.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );

        let mut response_pdu = vec![3, 20];
        response_pdu.extend_from_slice(&[0x12, 0x34].repeat(10));
        device
            .write_all(&rtu_frame(1, &response_pdu))
            .await
            .unwrap();
        assert_eq!(
            read_bytes(&mut client, 29).await,
            tcp_request(0x1234, 1, &response_pdu)
        );

        let request = tcp_request(0xabcd, 42, &[0x41, 0x12, 0x34]);
        client.write_all(&request).await.unwrap();
        assert_eq!(
            read_bytes(&mut device, 6).await,
            rtu_frame(42, &[0x41, 0x12, 0x34])
        );
        device.write_all(&rtu_frame(42, &[0xc1, 2])).await.unwrap();
        assert_eq!(
            read_bytes(&mut client, 9).await,
            tcp_request(0xabcd, 42, &[0xc1, 2])
        );
        drop(client);

        // The rejected connection does not prevent a later client from connecting.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let mut next = TcpStream::connect(address).await.unwrap();
        next.write_all(&tcp_request(8, 2, &[6, 0, 1, 0, 2]))
            .await
            .unwrap();
        assert_eq!(
            read_bytes(&mut device, 8).await,
            rtu_frame(2, &[6, 0, 1, 0, 2])
        );
        device
            .write_all(&rtu_frame(2, &[6, 0, 1, 0, 2]))
            .await
            .unwrap();
        assert_eq!(
            read_bytes(&mut next, 12).await,
            tcp_request(8, 2, &[6, 0, 1, 0, 2])
        );
        task.abort();
    }

    #[tokio::test]
    async fn rejects_invalid_and_broadcast_requests_without_serial_traffic() {
        let (address, mut device, task) = start_gateway().await;
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(&tcp_request(1, 0, &[6, 0, 1, 0, 2]))
            .await
            .unwrap();
        assert_eq!(
            read_bytes(&mut client, 9).await,
            tcp_request(1, 0, &[0x86, 0x0a])
        );
        client
            .write_all(&tcp_request(2, 1, &[0x10, 0, 0, 0, 2, 2, 0, 1]))
            .await
            .unwrap();
        assert_eq!(
            read_bytes(&mut client, 9).await,
            tcp_request(2, 1, &[0x90, 3])
        );
        let mut byte = [0];
        assert!(
            timeout(Duration::from_millis(30), device.read(&mut byte))
                .await
                .is_err()
        );

        let mut invalid_header = tcp_request(3, 1, &[3, 0, 0, 0, 1]);
        invalid_header[3] = 1;
        client.write_all(&invalid_header).await.unwrap();
        let closed = timeout(Duration::from_secs(1), client.read(&mut byte))
            .await
            .unwrap();
        assert!(
            matches!(closed, Ok(0))
                || closed.is_err_and(|e| e.kind() == io::ErrorKind::ConnectionReset)
        );
        assert!(
            timeout(Duration::from_millis(30), device.read(&mut byte))
                .await
                .is_err()
        );
        task.abort();
    }

    #[tokio::test]
    async fn times_out_and_recovers_after_bad_and_late_frames() {
        let (address, mut device, task) = start_gateway().await;
        let mut client = TcpStream::connect(address).await.unwrap();
        let pdu = [3, 0, 0, 0, 1];
        client.write_all(&tcp_request(1, 7, &pdu)).await.unwrap();
        assert_eq!(read_bytes(&mut device, 8).await, rtu_frame(7, &pdu));
        let started = Instant::now();
        let mut bad_crc = rtu_frame(7, &[3, 2, 0, 1]);
        *bad_crc.last_mut().unwrap() ^= 1;
        device.write_all(&bad_crc).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        device.write_all(&rtu_frame(7, &[3, 0])).await.unwrap();

        let mut response = [0; 9];
        timeout(Duration::from_secs(4), client.read_exact(&mut response))
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(2900));
        assert_eq!(response, tcp_request(1, 7, &[0x83, 0x0b]).as_slice());

        device
            .write_all(&rtu_frame(7, &[3, 2, 0, 9]))
            .await
            .unwrap();
        client.write_all(&tcp_request(2, 8, &pdu)).await.unwrap();
        assert_eq!(read_bytes(&mut device, 8).await, rtu_frame(8, &pdu));
        device
            .write_all(&rtu_frame(7, &[3, 2, 0, 9]))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        device
            .write_all(&rtu_frame(8, &[3, 2, 0, 2]))
            .await
            .unwrap();
        assert_eq!(
            read_bytes(&mut client, 11).await,
            tcp_request(2, 8, &[3, 2, 0, 2])
        );
        task.abort();
    }
}
