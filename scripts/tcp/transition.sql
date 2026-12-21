-- Input words: phase, cn, sn, src, dst, hdr, flags, seq_no, ack_no, n.
-- Each SELECT composes the previous projection, all in one L2S1 plan.
SELECT phase, cn, sn, src, dst, hdr, seq_no, ack_no, n,
       tcp_kind(flags,n,ack_no) AS kind, seq_no+1 AS syn_end
FROM step;

SELECT phase, cn, sn, src, dst, hdr, seq_no, ack_no, n, kind,
       tcp_wrap(syn_end) AS after_syn
FROM step;

SELECT phase, cn, sn, src, dst, hdr, seq_no, ack_no, n,
       tcp_special(phase,kind,seq_no,cn,after_syn) AS special,
       tcp_in_order(phase,kind) AS normal
FROM step;

SELECT phase, cn, sn, seq_no, n,
       tcp_event(src,dst,hdr,special,seq_no,cn,ack_no,sn,normal) AS ev
FROM step;

SELECT tcp_phase(phase,ev) AS next_phase,
       tcp_advance(cn,seq_no,n,ev) AS raw_cn,
       tcp_advance(sn,sn,n,ev) AS raw_sn,
       ev, sn, n
FROM step;

-- State prefix, proposed action and five action arguments.
SELECT next_phase, tcp_wrap(raw_cn) AS new_cn, tcp_wrap(raw_sn) AS new_sn,
       ev AS action, tcp_reply_seq(sn,ev) AS reply_seq,
       tcp_reply_count(ev) AS reply_count, tcp_reply_flags(ev,1) AS flag_one,
       tcp_reply_flags(ev,2) AS flag_two, tcp_echo_bytes(ev,n) AS echo_bytes
FROM step;
