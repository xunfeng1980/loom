; One FP32 accumulator per lane. A partial group loads only valid elements.
  %pr = getelementptr ptr, ptr %args, i64 6
  %rp = load ptr, ptr %pr
  %rows = load i64, ptr %rp
  %full = and i64 %n, -4
  br label %matrix
matrix:
  %i = phi i64 [0, %entry], [%next, %write]
  %base = mul i64 %i, %n
  %row = getelementptr float, ptr %a, i64 %base
  br label %group
group:
  %j = phi i64 [0, %matrix], [%jn, %compute]
  %sum = phi <4 x float> [zeroinitializer, %matrix], [%acc, %compute]
  %xp = getelementptr float, ptr %row, i64 %j
  %yp = getelementptr float, ptr %b, i64 %j
  %wide = icmp ult i64 %j, %full
  br i1 %wide, label %vector, label %tail
vector:
  %vx = load <4 x float>, ptr %xp, align 4
  %vy = load <4 x float>, ptr %yp, align 4
  br label %compute
tail:
  %k = phi i64 [0, %group], [%kn, %tail]
  %xx = phi <4 x float> [zeroinitializer, %group], [%tx, %tail]
  %yy = phi <4 x float> [zeroinitializer, %group], [%ty, %tail]
  %px = getelementptr float, ptr %xp, i64 %k
  %py = getelementptr float, ptr %yp, i64 %k
  %xk = load float, ptr %px
  %yk = load float, ptr %py
  %tx = insertelement <4 x float> %xx, float %xk, i64 %k
  %ty = insertelement <4 x float> %yy, float %yk, i64 %k
  %kn = add i64 %k, 1
  %pos = add i64 %j, %kn
  %end = icmp eq i64 %pos, %n
  br i1 %end, label %compute, label %tail
compute:
  %x = phi <4 x float> [%vx, %vector], [%tx, %tail]
  %y = phi <4 x float> [%vy, %vector], [%ty, %tail]
  ; MATVEC_PRODUCT
  %acc = fadd <4 x float> %sum, %prod
  %jn = add i64 %j, 4
  %done = icmp uge i64 %jn, %n
  br i1 %done, label %write, label %group
write:
  %high = shufflevector <4 x float> %acc, <4 x float> poison, <4 x i32> <i32 2,i32 3,i32 0,i32 1>
  %pairs = fadd <4 x float> %acc, %high
  %even = extractelement <4 x float> %pairs, i32 0
  %odd = extractelement <4 x float> %pairs, i32 1
  %result = fadd float %even, %odd
  %dst = getelementptr float, ptr %out, i64 %i
  store float %result, ptr %dst, align 4
  %next = add i64 %i, 1
  %last = icmp eq i64 %next, %rows
  br i1 %last, label %exit, label %matrix
exit:
