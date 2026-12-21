%inv = call double @invrms(ptr %a, i64 %n)
  br label %loop
loop:
  %i = phi i64 [0, %entry], [%next, %loop]
  %xp = getelementptr double, ptr %a, i64 %i
  %yp = getelementptr double, ptr %b, i64 %i
  %x = load double, ptr %xp
  %y = load double, ptr %yp
  %u = fmul double %x, %inv
  %weight = fadd double %y, 1.0
  %val = fmul double %u, %weight
  %dst = getelementptr double, ptr %out, i64 %i
  store double %val, ptr %dst
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, %n
  br i1 %done, label %exit, label %loop
exit:
