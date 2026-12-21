; A = Q || gate. B = n chronological (K || V) frames, each 512 doubles.
  %scores = alloca [64 x double], align 8
  br label %score
score:
  %i = phi i64 [0, %entry], [%in, %score]
  %max = phi double [0xFFEFFFFFFFFFFFFF, %entry], [%mx, %score]
  %off = mul i64 %i, 512
  %k = getelementptr double, ptr %b, i64 %off
  %dot = call double @dot(ptr %a, ptr %k, i64 256)
  %z = fmul double %dot, 0.0625
  %dst = getelementptr double, ptr %scores, i64 %i
  store double %z, ptr %dst
  %higher = fcmp ogt double %z, %max
  %mx = select i1 %higher, double %z, double %max
  %in = add i64 %i, 1
  %ready = icmp eq i64 %in, %n
  br i1 %ready, label %softmax, label %score
softmax:
  %j = phi i64 [0, %score], [%jn, %softmax]
  %sum = phi double [0.0, %score], [%den, %softmax]
  %ptr = getelementptr double, ptr %scores, i64 %j
  %raw = load double, ptr %ptr
  %stable = fsub double %raw, %mx
  %w = call double %exp(double %stable)
  store double %w, ptr %ptr
  %den = fadd double %sum, %w
  %jn = add i64 %j, 1
  %normalized = icmp eq i64 %jn, %n
  br i1 %normalized, label %channel, label %softmax
channel:
  %d = phi i64 [0, %softmax], [%dn, %gate]
  %base = add i64 %d, 256
  br label %weighted
weighted:
  %t = phi i64 [0, %channel], [%tn, %weighted]
  %acc = phi double [0.0, %channel], [%total, %weighted]
  %stride = mul i64 %t, 512
  %index = add i64 %stride, %base
  %vp = getelementptr double, ptr %b, i64 %index
  %v = load double, ptr %vp
  %sp = getelementptr double, ptr %scores, i64 %t
  %prob = load double, ptr %sp
  %prod = fmul double %prob, %v
  %total = fadd double %acc, %prod
  %tn = add i64 %t, 1
  %last = icmp eq i64 %tn, %n
  br i1 %last, label %gate, label %weighted
gate:
  %gp = getelementptr double, ptr %a, i64 %base
  %g = load double, ptr %gp
  %s = call double @sigmoid(ptr %exp, double %g)
  %context = fdiv double %total, %den
  %result = fmul double %context, %s
  %op = getelementptr double, ptr %out, i64 %d
  store double %result, ptr %op
  %dn = add i64 %d, 1
  %done = icmp eq i64 %dn, 256
  br i1 %done, label %exit, label %channel
exit:
