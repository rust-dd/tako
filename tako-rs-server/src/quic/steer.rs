//! A Linux socket filter that sends a datagram straight to the worker its connection ID names, as
//! [`Router`](super::route::Router) otherwise does by a hand-over.

use std::io;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;

use libc::BPF_ABS;
use libc::BPF_ADD;
use libc::BPF_ALU;
use libc::BPF_B;
use libc::BPF_JGE;
use libc::BPF_JMP;
use libc::BPF_JSET;
use libc::BPF_K;
use libc::BPF_LD;
use libc::BPF_LDX;
use libc::BPF_LEN;
use libc::BPF_LSH;
use libc::BPF_MEM;
use libc::BPF_MISC;
use libc::BPF_OR;
use libc::BPF_RET;
use libc::BPF_RSH;
use libc::BPF_ST;
use libc::BPF_TAX;
use libc::BPF_W;
use libc::BPF_X;
use libc::BPF_XOR;

/// The filter's answer for a datagram it does not place: past the last socket, so the kernel
/// picks one by the addresses, as it does without a filter.
const NO_SOCKET: u32 = u32::MAX;
/// The memory word after those of the hash that holds the nonce.
const NONCE: u32 = 4;

/// Attaches the filter for IDs masked with `key` to a listener's `sockets`, given in the order they
/// were bound.
pub(super) fn attach(sockets: &[UdpSocket], key: [u32; 2]) -> io::Result<()> {
  let port = sockets[0].local_addr()?.port();
  // The kernel numbers all sockets on the port, and the filter of the server that has the first
  // ones must stay while a new server starts beside it.
  if on_port(port) != sockets.len() {
    return Err(io::Error::other("another server listens on the port"));
  }
  let mut code = program(key);
  let filter = libc::sock_fprog {
    len: code.len() as u16,
    filter: code.as_mut_ptr(),
  };
  // SAFETY: the kernel copies `filter` and the `len` instructions it points to, both alive here.
  let result = unsafe {
    libc::setsockopt(
      sockets[0].as_raw_fd(),
      libc::SOL_SOCKET,
      libc::SO_ATTACH_REUSEPORT_CBPF,
      (&raw const filter).cast(),
      size_of::<libc::sock_fprog>() as libc::socklen_t,
    )
  };
  if result == 0 {
    Ok(())
  } else {
    Err(io::Error::last_os_error())
  }
}

/// How many UDP sockets this network namespace has on `port`.
fn on_port(port: u16) -> usize {
  let port = format!(":{port:04X}");
  ["/proc/net/udp", "/proc/net/udp6"]
    .into_iter()
    .filter_map(|table| std::fs::read_to_string(table).ok())
    .map(|table| {
      let addresses = table
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1));
      addresses.filter(|local| local.ends_with(&port)).count()
    })
    .sum()
}

/// `Key::worker` of a short header's connection ID, in classic BPF.
fn program([k0, k1]: [u32; 2]) -> Vec<libc::sock_filter> {
  let mut code = Program(Vec::with_capacity(320));
  code.op(BPF_LD | BPF_W | BPF_LEN, 0);
  code.jump(BPF_JGE, 9, 0, 2);
  code.op(BPF_LD | BPF_B | BPF_ABS, 0);
  code.jump(BPF_JSET, 0x80, 0, 1);
  code.op(BPF_RET | BPF_K, NO_SOCKET);
  code.op(BPF_LD | BPF_W | BPF_ABS, 1);
  code.op(BPF_ST, NONCE);
  code.op(BPF_ALU | BPF_XOR | BPF_K, k1 ^ 0x7465_6462);
  code.op(BPF_ST, 3);
  for (word, value) in [(0, k0), (1, k1), (2, k0 ^ 0x6c79_6765)] {
    code.op(BPF_LD, value);
    code.op(BPF_ST, word);
  }
  code.sip_round();
  code.load(0, NONCE);
  code.op(BPF_ALU | BPF_XOR | BPF_X, 0);
  code.op(BPF_ST, 0);
  code.op(BPF_LD | BPF_MEM, 2);
  code.op(BPF_ALU | BPF_XOR | BPF_K, 0xff);
  code.op(BPF_ST, 2);
  for _ in 0..3 {
    code.sip_round();
  }
  code.load(1, 3);
  code.op(BPF_ALU | BPF_XOR | BPF_X, 0);
  code.op(BPF_MISC | BPF_TAX, 0);
  code.op(BPF_LD | BPF_W | BPF_ABS, 5);
  code.op(BPF_ALU | BPF_XOR | BPF_X, 0);
  code.op(BPF_RET | libc::BPF_A, 0);
  code.0
}

struct Program(Vec<libc::sock_filter>);

impl Program {
  fn op(&mut self, code: u32, k: u32) {
    self.push(code, 0, 0, k);
  }

  fn jump(&mut self, test: u32, k: u32, jt: u8, jf: u8) {
    self.push(BPF_JMP | test | BPF_K, jt, jf, k);
  }

  fn push(&mut self, code: u32, jt: u8, jf: u8, k: u32) {
    let code = code as u16;
    self.0.push(libc::sock_filter { code, jt, jf, k });
  }

  /// Memory words `a` and `x` into the two registers.
  fn load(&mut self, a: u32, x: u32) {
    self.op(BPF_LDX | BPF_MEM, x);
    self.op(BPF_LD | BPF_MEM, a);
  }

  fn add(&mut self, to: u32, from: u32) {
    self.load(to, from);
    self.op(BPF_ALU | BPF_ADD | BPF_X, 0);
    self.op(BPF_ST, to);
  }

  fn rotate(&mut self, word: u32, by: u32) {
    self.op(BPF_LD | BPF_MEM, word);
    self.op(BPF_ALU | BPF_LSH | BPF_K, by);
    self.op(BPF_MISC | BPF_TAX, 0);
    self.op(BPF_LD | BPF_MEM, word);
    self.op(BPF_ALU | BPF_RSH | BPF_K, 32 - by);
    self.op(BPF_ALU | BPF_OR | BPF_X, 0);
  }

  fn rotate_xor(&mut self, to: u32, by: u32, with: u32) {
    self.rotate(to, by);
    self.op(BPF_LDX | BPF_MEM, with);
    self.op(BPF_ALU | BPF_XOR | BPF_X, 0);
    self.op(BPF_ST, to);
  }

  /// The `sip_round` of `Key::mask` on memory words 0 to 3.
  fn sip_round(&mut self) {
    self.add(0, 1);
    self.rotate_xor(1, 5, 0);
    self.rotate(0, 16);
    self.op(BPF_ST, 0);
    self.add(2, 3);
    self.rotate_xor(3, 8, 2);
    self.add(0, 3);
    self.rotate_xor(3, 7, 0);
    self.add(2, 1);
    self.rotate_xor(1, 13, 2);
    self.rotate(2, 16);
    self.op(BPF_ST, 2);
  }
}
