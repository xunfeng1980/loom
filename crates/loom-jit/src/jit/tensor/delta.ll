; A = Q,K,V,Z,gamma (128 each), a,b,dt_bias,A_log.
; B = n previous [unit K, delta, cumulative log decay] records. At t=0
; the single zero record represents the zero initial state.
; Output = next history record followed by 128 gated context values.
  %kp = getelementptr double, ptr %a, i64 128
  %dp = getelementptr double, ptr %out, i64 128
  %context = getelementptr double, ptr %out, i64 257
  %q2 = call double @dot(ptr %a, ptr %a, i64 128)
  %k2 = call double @dot(ptr %kp, ptr %kp, i64 128)
  %qe = fadd double %q2, 1.0e-6
  %ke = fadd double %k2, 1.0e-6
  %qr = call double @llvm.sqrt.f64(double %qe)
  %kr = call double @llvm.sqrt.f64(double %ke)
  %qs = fdiv double 0x3FB6A09E667F3BCC, %qr
  %ks = fdiv double 1.0, %kr
  br label %key
key:
  %i = phi i64 [0,%entry], [%in,%key]
  %src = getelementptr double, ptr %kp, i64 %i
  %raw = load double, ptr %src
  %key_i = fmul double %raw, %ks
  %dst = getelementptr double, ptr %out, i64 %i
  store double %key_i, ptr %dst
  %in = add i64 %i, 1
  %key_done = icmp eq i64 %in, 128
  br i1 %key_done, label %params, label %key
params:
  %pa = getelementptr double, ptr %a, i64 640
  %pbeta = getelementptr double, ptr %a, i64 641
  %pdt = getelementptr double, ptr %a, i64 642
  %plog = getelementptr double, ptr %a, i64 643
  %u = load double, ptr %pa
  %v = load double, ptr %pbeta
  %dt = load double, ptr %pdt
  %alog = load double, ptr %plog
  %beta = call double @sigmoid(ptr %exp, double %v)
  %step = fadd double %u, %dt
  %abs = call double @llvm.fabs.f64(double %step)
  %neg = fneg double %abs
  %e = call double %exp(double %neg)
  %pl = getelementptr ptr, ptr %args, i64 3
  %log1p = load ptr, ptr %pl
  %soft = call double %log1p(double %e)
  %pos = fcmp ogt double %step, 0.0
  %relu = select i1 %pos, double %step, double 0.0
  %plus = fadd double %soft, %relu
  %rate = call double %exp(double %alog)
  %change = fmul double %rate, %plus
  %size = mul i64 %n, 257
  %end = sub i64 %size, 1
  %prevp = getelementptr double, ptr %b, i64 %end
  %prev = load double, ptr %prevp
  %cum = fsub double %prev, %change
  %cp = getelementptr double, ptr %out, i64 256
  store double %cum, ptr %cp
  %qk = call double @dot(ptr %a, ptr %out, i64 128)
  %self = fmul double %qk, %qs
  %kk = alloca [64 x double], align 8
  %qkeys = alloca [64 x double], align 8
  br label %history
history:
  %t = phi i64 [0,%params], [%tn,%history]
  %start = mul i64 %t, 257
  %old = getelementptr double, ptr %b, i64 %start
  %old_cp = getelementptr double, ptr %old, i64 256
  %old_c = load double, ptr %old_cp
  %diff = fsub double %cum, %old_c
  %decay = call double %exp(double %diff)
  %kdot = call double @dot(ptr %old, ptr %out, i64 128)
  %qdot = call double @dot(ptr %old, ptr %a, i64 128)
  %scaled = fmul double %qdot, %qs
  %pk = fmul double %kdot, %decay
  %pq = fmul double %scaled, %decay
  %pkp = getelementptr double, ptr %kk, i64 %t
  %pqp = getelementptr double, ptr %qkeys, i64 %t
  store double %pk, ptr %pkp
  store double %pq, ptr %pqp
  %tn = add i64 %t, 1
  %history_done = icmp eq i64 %tn, %n
  br i1 %history_done, label %channel, label %history
channel:
  %j = phi i64 [0,%history], [%jn,%update]
  %base = add i64 %j, 128
  br label %memory
memory:
  %r = phi i64 [0,%channel], [%rn,%memory]
  %p = phi double [0.0,%channel], [%pred,%memory]
  %m = phi double [0.0,%channel], [%prior,%memory]
  %stride = mul i64 %r, 257
  %off = add i64 %stride, %base
  %delta_p = getelementptr double, ptr %b, i64 %off
  %dv = load double, ptr %delta_p
  %wk = getelementptr double, ptr %kk, i64 %r
  %wq = getelementptr double, ptr %qkeys, i64 %r
  %kcoef = load double, ptr %wk
  %qcoef = load double, ptr %wq
  %termk = fmul double %dv, %kcoef
  %termq = fmul double %dv, %qcoef
  %pred = fadd double %p, %termk
  %prior = fadd double %m, %termq
  %rn = add i64 %r, 1
  %last = icmp eq i64 %rn, %n
  br i1 %last, label %update, label %memory
update:
  %vptr = getelementptr double, ptr %kp, i64 %base
  %value = load double, ptr %vptr
  %error = fsub double %value, %pred
  %delta = fmul double %error, %beta
  %dout = getelementptr double, ptr %dp, i64 %j
  store double %delta, ptr %dout
  %part = fmul double %self, %delta
  %y = fadd double %prior, %part
  %yout = getelementptr double, ptr %context, i64 %j
  store double %y, ptr %yout
  %jn = add i64 %j, 1
  %updated = icmp eq i64 %jn, 128
  br i1 %updated, label %norm, label %channel
norm:
  %inv = call double @invrms(ptr %context, i64 128)
  %zp = getelementptr double, ptr %a, i64 384
  %gamma = getelementptr double, ptr %a, i64 512
  br label %gate
gate:
  %c = phi i64 [0,%norm], [%cn,%gate]
  %zptr = getelementptr double, ptr %zp, i64 %c
  %gptr = getelementptr double, ptr %gamma, i64 %c
  %yptr = getelementptr double, ptr %context, i64 %c
  %z = load double, ptr %zptr
  %g = load double, ptr %gptr
  %val = load double, ptr %yptr
  %normalized = fmul double %val, %inv
  %weighted = fmul double %normalized, %g
  %s = call double @sigmoid(ptr %exp, double %z)
  %zy = fmul double %weighted, %z
  %result = fmul double %zy, %s
  store double %result, ptr %yptr
  %cn = add i64 %c, 1
  %done = icmp eq i64 %cn, 128
  br i1 %done, label %exit, label %gate
exit:
