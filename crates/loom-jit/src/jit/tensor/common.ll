; Internal helpers for the tensor projection templates. Every loop count is positive.
declare double @llvm.sqrt.f64(double)
declare double @llvm.fabs.f64(double)

define internal double @dot(ptr %x, ptr %y, i64 %len) {
entry:
  br label %loop
loop:
  %i = phi i64 [0, %entry], [%next, %loop]
  %sum = phi double [0.0, %entry], [%acc, %loop]
  %xp = getelementptr double, ptr %x, i64 %i
  %yp = getelementptr double, ptr %y, i64 %i
  %u = load double, ptr %xp
  %v = load double, ptr %yp
  %product = fmul double %u, %v
  %acc = fadd double %sum, %product
  %next = add i64 %i, 1
  %done = icmp eq i64 %next, %len
  br i1 %done, label %exit, label %loop
exit:
  ret double %acc
}

define internal double @invrms(ptr %x, i64 %len) {
  %ss = call double @dot(ptr %x, ptr %x, i64 %len)
  %d = uitofp i64 %len to double
  %mean = fdiv double %ss, %d
  %eps = fadd double %mean, 1.0e-6
  %root = call double @llvm.sqrt.f64(double %eps)
  %inv = fdiv double 1.0, %root
  ret double %inv
}

define internal double @sigmoid(ptr %exp, double %x) {
  %abs = call double @llvm.fabs.f64(double %x)
  %neg = fneg double %abs
  %e = call double %exp(double %neg)
  %den = fadd double %e, 1.0
  %positive = fcmp oge double %x, 0.0
  %numerator = select i1 %positive, double 1.0, double %e
  %s = fdiv double %numerator, %den
  ret double %s
}

define i32 @loom_jit_loop(ptr %args, i64 %n, ptr %out) {
entry:
  %a = load ptr, ptr %args
  %pb = getelementptr ptr, ptr %args, i64 1
  %b = load ptr, ptr %pb
  %pe = getelementptr ptr, ptr %args, i64 2
  %exp = load ptr, ptr %pe
