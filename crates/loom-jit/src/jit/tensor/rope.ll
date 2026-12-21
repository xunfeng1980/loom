; A = head[256], B = gamma[256] || position. Partial rotary width 64.
  %inv = call double @invrms(ptr %a, i64 256)
  %pp = getelementptr double, ptr %b, i64 256
  %position = load double, ptr %pp
  %ps = getelementptr ptr, ptr %args, i64 4
  %sin = load ptr, ptr %ps
  %pc = getelementptr ptr, ptr %args, i64 5
  %cos = load ptr, ptr %pc
  br label %normalize
normalize:
  %j = phi i64 [0, %entry], [%jn, %normalize]
  %xp = getelementptr double, ptr %a, i64 %j
  %yp = getelementptr double, ptr %b, i64 %j
  %x = load double, ptr %xp
  %y = load double, ptr %yp
  %scale = fadd double %y, 1.0
  %u = fmul double %x, %inv
  %norm = fmul double %u, %scale
  %dst = getelementptr double, ptr %out, i64 %j
  store double %norm, ptr %dst
  %jn = add i64 %j, 1
  %ready = icmp eq i64 %jn, 256
  br i1 %ready, label %rotate, label %normalize
rotate:
  %i = phi i64 [0, %normalize], [%next, %rotate]
  %idx = uitofp i64 %i to double
  ; -log(1e7)/32
  %p = fmul double %idx, 0xBFE01E3B843EAA73
  %freq = call double %exp(double %p)
  %angle = fmul double %freq, %position
  %s = call double %sin(double %angle)
  %c = call double %cos(double %angle)
  %lo = getelementptr double, ptr %out, i64 %i
  %hi = getelementptr double, ptr %lo, i64 32
  %l = load double, ptr %lo
  %h = load double, ptr %hi
  %ls = fmul double %l, %s
  %lc = fmul double %l, %c
  %hs = fmul double %h, %s
  %hc = fmul double %h, %c
  %first = fsub double %lc, %hs
  %second = fadd double %hc, %ls
  store double %first, ptr %lo
  store double %second, ptr %hi
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, 32
  br i1 %done, label %exit, label %rotate
exit:
