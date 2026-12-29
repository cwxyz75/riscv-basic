//! The counters (NET-SPEC 6.7): 64-bit, named, readable through `GetStats`.

macro_rules! counters {
    ($($name:ident),* $(,)?) => {
        /// Every counter of the core.
        #[derive(Default, Clone, Debug, PartialEq, Eq)]
        pub struct Counters { $(pub $name: u64,)* }

        impl Counters {
            /// How many counters there are.
            pub const COUNT: usize = [$(stringify!($name)),*].len();

            /// `(name id, name, value)` in a fixed order: the id is the position, stable across builds of one version.
            pub fn pairs(&self) -> [(u16, &'static str, u64); Self::COUNT] {
                let mut i = 0u16;
                [$({
                    let p = (i, stringify!($name), self.$name);
                    i += 1;
                    let _ = i;
                    p
                }),*]
            }
        }
    };
}
counters!(
    rx_frames,
    rx_runt,
    rx_not_for_us,
    rx_unknown_ethertype,
    rx_arp_malformed,
    rx_arp_unconfigured,
    rx_ip_malformed,
    rx_ip_checksum,
    rx_fragment,
    rx_ttl,
    rx_ip_not_for_us,
    rx_unknown_protocol,
    rx_icmp_malformed,
    rx_udp_malformed,
    icmp_echo_replies_sent,
    icmp_echo_rate_limited,
    icmp_echo_ignored,
    icmp_unmatched,
    icmp_unreachable_received,
    icmp_other,
    icmp_unreachable_sent,
    icmp_unreachable_rate_limited,
    udp_delivered,
    udp_no_port,
    arp_requests_sent,
    arp_replies_sent,
    arp_queue_dropped,
    arp_failed,
    arp_evictions,
    tx_frames,
    tx_link_down,
    tx_queue_full,
    tx_too_big,
    // S8 follow-up: a received destination-unreachable is routed to the transport it quotes (S9-SPEC 18.4)
    icmp_error_udp,
    icmp_error_tcp,
    icmp_error_other_protocol,
    icmp_error_malformed,
    // S9 step 4a: TCP in the core
    tcp_checksum,
    tcp_bad_header,
    tcp_no_connection,
    tcp_rst_sent,
    tcp_rst_rate_limited,
    tcp_listen_overflow,
    tcp_orphan_reset,
    tcp_loopback_dropped,
    tcp_tx_no_route,
    // net-limits 1: window scaling (RFC 7323 section 2) and the out-of-order bound
    tcp_wscale_on,
    tcp_wscale_clamped,
    tcp_ooo_pruned,
    tcp_ooo_dropped,
    // net-limits 2: the owner's grants of growth, and TIME-WAIT past its ceiling
    tcp_grow_refused,
    tcp_rcvbuf_grown,
    tcp_sndbuf_grown,
    tcp_tw_overflow,
    tcp_no_memory,
    // net-limits 4: the neighbour table and the frame queues
    arp_table_full,
    arp_no_memory,
    frame_budget_drops,
    // SKT5: a connected UDP endpoint drops other senders' datagrams
    udp_filtered,
    // a packet from the wire with a loopback source
    rx_martian,
    // S9-SPEC 5.15: the rest of the per-stack TCP set (sums over every connection, TIME-WAIT records included)
    tcp_segs_in,
    tcp_segs_out,
    tcp_challenge_ack,
    tcp_retransmit_timeout,
    tcp_fast_retransmit,
    tcp_partial_ack,
    tcp_persist_probe,
    tcp_delayed_ack,
    tcp_reset_received,
    tcp_timed_out,
    tcp_orphans,
    tcp_options_seen,
);
