; Two independent rows per SIMD register. Keep each row's original
; left-to-right FP64 sum, including for an odd final row.
  %pr = getelementptr ptr, ptr %args, i64 6
  %rp = load ptr, ptr %pr
  %rows = load i64, ptr %rp
  %pairs = and i64 %rows, -2
  %single = icmp eq i64 %pairs, 0
  br i1 %single, label %tail, label %matrix
matrix:
  %i = phi i64 [0, %entry], [%next, %write]
  %base = mul i64 %i, %n
  %row0 = getelementptr double, ptr %a, i64 %base
  %row1 = getelementptr double, ptr %row0, i64 %n
  br label %dot2
dot2:
  %j = phi i64 [0, %matrix], [%jn, %dot2]
  %sum = phi <2 x double> [zeroinitializer, %matrix], [%acc, %dot2]
  %p0 = getelementptr double, ptr %row0, i64 %j
  %p1 = getelementptr double, ptr %row1, i64 %j
  %py = getelementptr double, ptr %b, i64 %j
  %a0 = load double, ptr %p0
  %a1 = load double, ptr %p1
  %y = load double, ptr %py
  %first = insertelement <2 x double> poison, double %a0, i32 0
  %x = insertelement <2 x double> %first, double %a1, i32 1
  %lane = insertelement <2 x double> poison, double %y, i32 0
  %yy = shufflevector <2 x double> %lane, <2 x double> poison, <2 x i32> zeroinitializer
  %prod = fmul <2 x double> %x, %yy
  %acc = fadd <2 x double> %sum, %prod
  %jn = add i64 %j, 1
  %done = icmp eq i64 %jn, %n
  br i1 %done, label %write, label %dot2
write:
  %dst = getelementptr double, ptr %out, i64 %i
  store <2 x double> %acc, ptr %dst, align 8
  %next = add i64 %i, 2
  %last = icmp eq i64 %next, %pairs
  br i1 %last, label %check, label %matrix
check:
  %even = icmp eq i64 %pairs, %rows
  br i1 %even, label %exit, label %tail
tail:
  %offset = mul i64 %pairs, %n
  %row = getelementptr double, ptr %a, i64 %offset
  %scalar = call double @dot(ptr %row, ptr %b, i64 %n)
  %end = getelementptr double, ptr %out, i64 %pairs
  store double %scalar, ptr %end
  br label %exit
exit:
