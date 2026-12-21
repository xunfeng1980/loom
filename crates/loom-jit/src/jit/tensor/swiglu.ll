br label %loop
loop:
  %i = phi i64 [0, %entry], [%next, %loop]
  %xp = getelementptr double, ptr %a, i64 %i
  %yp = getelementptr double, ptr %b, i64 %i
  %x = load double, ptr %xp
  %y = load double, ptr %yp
  %s = call double @sigmoid(ptr %exp, double %x)
  %gate = fmul double %s, %x
  %val = fmul double %gate, %y
  %dst = getelementptr double, ptr %out, i64 %i
  store double %val, ptr %dst
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, %n
  br i1 %done, label %exit, label %loop
exit:
