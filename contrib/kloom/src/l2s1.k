module L2S1-SYNTAX
  imports INT
  imports BOOL
  imports STRING

  syntax Type ::= "i32" | "i64" | "bool"

  syntax Expr ::= "i32" "(" Int ")"
                | "i64" "(" Int ")"
                | "bool" "(" Bool ")"
                | "null" "(" Type ")"
                | "field" "(" Int ")"
                | "cast64" "(" Expr ")"
                | "ite" "(" Expr "," Expr "," Expr ")"
                | "add32" "(" Expr "," Expr ")"
                | "sub32" "(" Expr "," Expr ")"
                | "mul32" "(" Expr "," Expr ")"
                | "add64" "(" Expr "," Expr ")"
                | "sub64" "(" Expr "," Expr ")"
                | "mul64" "(" Expr "," Expr ")"
                | "eq" "(" Expr "," Expr ")"
                | "ne" "(" Expr "," Expr ")"
                | "lt" "(" Expr "," Expr ")"
                | "le" "(" Expr "," Expr ")"
                | "gt" "(" Expr "," Expr ")"
                | "ge" "(" Expr "," Expr ")"
                | "not" "(" Expr ")"
                | "and" "(" Expr "," Expr ")"
                | "or" "(" Expr "," Expr ")"
                | "isNull" "(" Expr ")"
                | "isNotNull" "(" Expr ")"

  syntax Exprs ::= List{Expr,","}
  syntax Row ::= "row" "[" Exprs "]"
  syntax Rows ::= List{Row,","}
  syntax Rel ::= "read" "[" Rows "]"
               | "filter" "(" Expr "," Rel ")"
               | "project" "[" Exprs "]" "(" Rel ")"
  syntax Program ::= "l2s1" "(" Int "," Int "," Rel ")"
endmodule

module L2S1-SEMANTICS
  imports L2S1-SYNTAX
  imports INT
  imports BOOL
  imports LIST
  imports STRING

  syntax Status ::= "ok" | "step_budget" | "output_cell_budget" | "execution"
  syntax Value ::= "i32v" "(" Int ")"
                 | "i64v" "(" Int ")"
                 | "boolv" "(" Bool ")"
                 | "nullv" "(" Type ")"
  syntax VRow ::= "vrow" "(" List ")"

  syntax Op ::= "filterOp" "(" Expr ")"
              | "projectOp" "(" Exprs ")"
  syntax Ops ::= List{Op,";"}
  syntax Pipeline ::= "pipeline" "(" Rows "," Ops ")"

  syntax Charge ::= "charged" "(" Int ")" | "chargeError" "(" Status ")"
  syntax EvalResult ::= "evalOk" "(" Value ")" | "evalError" "(" Status ")"
  syntax EvalListResult ::= "evalListOk" "(" List "," Int ")"
                          | "evalListError" "(" Status ")"
  syntax ApplyResult ::= "emitted" "(" List "," Int ")"
                       | "skipped" "(" Int ")"
                       | "applyError" "(" Status ")"
  syntax RunResult ::= "runOk" "(" Int "," List ")" | "runError" "(" Status ")"

  configuration
    <T>
      <k> $PGM:Program </k>
      <status> ok </status>
      <steps> 0 </steps>
      <values> "" </values>
    </T>

  syntax KItem ::= "finish" "(" RunResult ")"
  syntax RunResult ::= "execute" "(" Program ")" [function]

  rule <k> P:Program => finish(execute(P)) ... </k>
  rule <k> finish(runOk(S:Int, Rs:List)) => .K ... </k>
       <status> _ => ok </status>
       <steps> _ => S </steps>
       <values> _ => renderRows(Rs) </values>
  rule <k> finish(runError(S:Status)) => .K ... </k>
       <status> _ => S </status>
       <steps> _ => -1 </steps>
       <values> _ => "[]" </values>

  syntax Pipeline ::= "compile" "(" Rel "," Ops ")" [function]
  rule compile(read[Rs:Rows], Ops:Ops) => pipeline(Rs, Ops)
  rule compile(filter(E:Expr, R:Rel), Ops:Ops) => compile(R, filterOp(E) ; Ops)
  rule compile(project[Es:Exprs](R:Rel), Ops:Ops) => compile(R, projectOp(Es) ; Ops)

  syntax Int ::= "rowCount" "(" Rows ")" [function]
  rule rowCount(.Rows) => 0
  rule rowCount(_:Row, Rs:Rows) => 1 +Int rowCount(Rs)

  syntax RunResult ::= "start" "(" Pipeline "," Int "," Int ")" [function]
                     | "startCharged" "(" Charge "," Rows "," Ops "," Int "," Int ")" [function]
  rule execute(l2s1(MaxSteps:Int, MaxCells:Int, R:Rel))
    => start(compile(R, .Ops), MaxSteps, MaxCells)
  rule start(pipeline(Rs:Rows, Ops:Ops), MaxSteps:Int, MaxCells:Int)
    => startCharged(charge(0, rowCount(Rs), MaxSteps), Rs, Ops, MaxSteps, MaxCells)
  rule startCharged(chargeError(S:Status), _:Rows, _:Ops, _:Int, _:Int) => runError(S)
  rule startCharged(charged(S:Int), Rs:Rows, Ops:Ops, MaxSteps:Int, MaxCells:Int)
    => scanRows(Rs, Ops, S, MaxSteps, MaxCells, .List)

  syntax Charge ::= "charge" "(" Int "," Int "," Int ")" [function]
  rule charge(S:Int, N:Int, Max:Int) => charged(S +Int N)
    requires S +Int N <=Int Max
  rule charge(_:Int, _:Int, _:Int) => chargeError(step_budget) [owise]

  syntax RunResult ::= "scanRows" "(" Rows "," Ops "," Int "," Int "," Int "," List ")" [function]
                     | "scanApplied" "(" ApplyResult "," Rows "," Ops "," Int "," Int "," List ")" [function]
  rule scanRows(.Rows, _:Ops, S:Int, _:Int, _:Int, Out:List) => runOk(S, Out)
  rule scanRows((row[Es:Exprs], Rs:Rows), Ops:Ops, S:Int, MaxSteps:Int, MaxCells:Int, Out:List)
    => scanRow(evalExprs(Es, .List, S, MaxSteps, .List), Rs, Ops, MaxSteps, MaxCells, Out)
  syntax RunResult ::= "scanRow" "(" EvalListResult "," Rows "," Ops "," Int "," Int "," List ")" [function]
  rule scanRow(evalListError(S:Status), _:Rows, _:Ops, _:Int, _:Int, _:List) => runError(S)
  rule scanRow(evalListOk(Vs:List, S:Int), Rs:Rows, Ops:Ops, MaxSteps:Int, MaxCells:Int, Out:List)
    => scanApplied(applyOps(Ops, vrow(Vs), S, MaxSteps, MaxCells, Out), Rs, Ops, MaxSteps, MaxCells, Out)
  rule scanApplied(applyError(S:Status), _:Rows, _:Ops, _:Int, _:Int, _:List) => runError(S)
  rule scanApplied(skipped(S:Int), Rs:Rows, Ops:Ops, MaxSteps:Int, MaxCells:Int, Out:List)
    => scanRows(Rs, Ops, S, MaxSteps, MaxCells, Out)
  rule scanApplied(emitted(Out:List, S:Int), Rs:Rows, Ops:Ops, MaxSteps:Int, MaxCells:Int, _:List)
    => scanRows(Rs, Ops, S, MaxSteps, MaxCells, Out)

  syntax ApplyResult ::= "applyOps" "(" Ops "," VRow "," Int "," Int "," Int "," List ")" [function]
                       | "rootEmit" "(" VRow "," Int "," Int "," List ")" [function]
                       | "applyFilter" "(" Charge "," Expr "," Ops "," VRow "," Int "," Int "," List ")" [function]
                       | "applyFilterCost" "(" Charge "," Expr "," Ops "," VRow "," Int "," Int "," List ")" [function]
                       | "applyFilterValue" "(" EvalResult "," Ops "," VRow "," Int "," Int "," Int "," List ")" [function]
                       | "applyProject" "(" Charge "," Exprs "," Ops "," VRow "," Int "," Int "," List ")" [function]
                       | "applyProjectValues" "(" EvalListResult "," Ops "," Int "," Int "," List ")" [function]
  rule applyOps(.Ops, R:VRow, S:Int, _:Int, MaxCells:Int, Out:List)
    => rootEmit(R, S, MaxCells, Out)
  rule applyOps((filterOp(E:Expr) ; Ops:Ops), R:VRow, S:Int, MaxSteps:Int, MaxCells:Int, Out:List)
    => applyFilter(charge(S, 1, MaxSteps), E, Ops, R, MaxSteps, MaxCells, Out)
  rule applyFilter(chargeError(S:Status), _:Expr, _:Ops, _:VRow, _:Int, _:Int, _:List) => applyError(S)
  rule applyFilter(charged(S:Int), E:Expr, Ops:Ops, vrow(Vs:List), MaxSteps:Int, MaxCells:Int, Out:List)
    => applyFilterCost(charge(S, exprSteps(E), MaxSteps), E, Ops, vrow(Vs), MaxSteps, MaxCells, Out)
  rule applyFilterCost(chargeError(S:Status), _:Expr, _:Ops, _:VRow, _:Int, _:Int, _:List) => applyError(S)
  rule applyFilterCost(charged(S:Int), E:Expr, Ops:Ops, vrow(Vs:List), MaxSteps:Int, MaxCells:Int, Out:List)
    => applyFilterValue(eval(E, Vs), Ops, vrow(Vs), S, MaxSteps, MaxCells, Out)
  rule applyFilterValue(evalError(S:Status), _:Ops, _:VRow, _:Int, _:Int, _:Int, _:List) => applyError(S)
  rule applyFilterValue(evalOk(boolv(true)), Ops:Ops, R:VRow, S:Int, MaxSteps:Int, MaxCells:Int, Out:List)
    => applyOps(Ops, R, S, MaxSteps, MaxCells, Out)
  rule applyFilterValue(evalOk(boolv(false)), _:Ops, _:VRow, S:Int, _:Int, _:Int, _:List) => skipped(S)
  rule applyFilterValue(evalOk(nullv(bool)), _:Ops, _:VRow, S:Int, _:Int, _:Int, _:List) => skipped(S)
  rule applyFilterValue(evalOk(_:Value), _:Ops, _:VRow, _:Int, _:Int, _:Int, _:List) => applyError(execution) [owise]

  rule applyOps((projectOp(Es:Exprs) ; Ops:Ops), R:VRow, S:Int, MaxSteps:Int, MaxCells:Int, Out:List)
    => applyProject(charge(S, 1, MaxSteps), Es, Ops, R, MaxSteps, MaxCells, Out)
  rule applyProject(chargeError(S:Status), _:Exprs, _:Ops, _:VRow, _:Int, _:Int, _:List) => applyError(S)
  rule applyProject(charged(S:Int), Es:Exprs, Ops:Ops, vrow(Vs:List), MaxSteps:Int, MaxCells:Int, Out:List)
    => applyProjectValues(evalExprs(Es, Vs, S, MaxSteps, .List), Ops, MaxSteps, MaxCells, Out)
  rule applyProjectValues(evalListError(S:Status), _:Ops, _:Int, _:Int, _:List) => applyError(S)
  rule applyProjectValues(evalListOk(Vs:List, S:Int), Ops:Ops, MaxSteps:Int, MaxCells:Int, Out:List)
    => applyOps(Ops, vrow(Vs), S, MaxSteps, MaxCells, Out)

  rule rootEmit(vrow(Vs:List), S:Int, MaxCells:Int, Out:List)
    => emitted(Out ListItem(vrow(Vs)), S)
    requires (sizeList(Out) +Int 1) *Int sizeList(Vs) <=Int MaxCells
  rule rootEmit(_:VRow, _:Int, _:Int, _:List) => applyError(output_cell_budget) [owise]

  syntax EvalListResult ::= "evalExprs" "(" Exprs "," List "," Int "," Int "," List ")" [function]
                          | "evalFirst" "(" Charge "," Expr "," Exprs "," List "," Int "," List ")" [function]
                          | "evalValue" "(" EvalResult "," Exprs "," List "," Int "," Int "," List ")" [function]
  rule evalExprs(.Exprs, _:List, S:Int, _:Int, Acc:List) => evalListOk(Acc, S)
  rule evalExprs((E:Expr, Es:Exprs), Vs:List, S:Int, MaxSteps:Int, Acc:List)
    => evalFirst(charge(S, exprSteps(E), MaxSteps), E, Es, Vs, MaxSteps, Acc)
  rule evalFirst(chargeError(S:Status), _:Expr, _:Exprs, _:List, _:Int, _:List) => evalListError(S)
  rule evalFirst(charged(S:Int), E:Expr, Es:Exprs, Vs:List, MaxSteps:Int, Acc:List)
    => evalValue(eval(E, Vs), Es, Vs, S, MaxSteps, Acc)
  rule evalValue(evalError(S:Status), _:Exprs, _:List, _:Int, _:Int, _:List) => evalListError(S)
  rule evalValue(evalOk(V:Value), Es:Exprs, Vs:List, S:Int, MaxSteps:Int, Acc:List)
    => evalExprs(Es, Vs, S, MaxSteps, Acc ListItem(V))

  syntax Int ::= "exprSteps" "(" Expr ")" [function]
  rule exprSteps(i32(_:Int)) => 1
  rule exprSteps(i64(_:Int)) => 1
  rule exprSteps(bool(_:Bool)) => 1
  rule exprSteps(null(_:Type)) => 1
  rule exprSteps(field(_:Int)) => 1
  rule exprSteps(cast64(E:Expr)) => 1 +Int exprSteps(E)
  rule exprSteps(ite(C:Expr, T:Expr, E:Expr)) => 1 +Int exprSteps(C) +Int exprSteps(T) +Int exprSteps(E)
  rule exprSteps(add32(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(sub32(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(mul32(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(add64(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(sub64(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(mul64(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(eq(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(ne(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(lt(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(le(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(gt(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(ge(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(not(E:Expr)) => 1 +Int exprSteps(E)
  rule exprSteps(and(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(or(A:Expr, B:Expr)) => 1 +Int exprSteps(A) +Int exprSteps(B)
  rule exprSteps(isNull(E:Expr)) => 1 +Int exprSteps(E)
  rule exprSteps(isNotNull(E:Expr)) => 1 +Int exprSteps(E)

  syntax EvalResult ::= "eval" "(" Expr "," List ")" [function]
                      | "evalField" "(" Int "," List ")" [function]
  rule eval(i32(N:Int), _:List) => evalOk(i32v(N))
  rule eval(i64(N:Int), _:List) => evalOk(i64v(N))
  rule eval(bool(B:Bool), _:List) => evalOk(boolv(B))
  rule eval(null(T:Type), _:List) => evalOk(nullv(T))
  rule eval(field(I:Int), Vs:List) => evalField(I, Vs)
  rule evalField(0, ListItem(V:Value) _:List) => evalOk(V)
  rule evalField(I:Int, ListItem(_:Value) Vs:List) => evalField(I -Int 1, Vs)
    requires I >Int 0
  rule evalField(_:Int, _:List) => evalError(execution) [owise]

  syntax EvalResult ::= "evalCast" "(" EvalResult ")" [function]
  rule eval(cast64(E:Expr), Vs:List) => evalCast(eval(E, Vs))
  rule evalCast(evalError(S:Status)) => evalError(S)
  rule evalCast(evalOk(i32v(N:Int))) => evalOk(i64v(N))
  rule evalCast(evalOk(nullv(i32))) => evalOk(nullv(i64))
  rule evalCast(evalOk(_:Value)) => evalError(execution) [owise]

  syntax EvalResult ::= "evalIte" "(" EvalResult "," Expr "," Expr "," List ")" [function]
  rule eval(ite(C:Expr, T:Expr, E:Expr), Vs:List) => evalIte(eval(C, Vs), T, E, Vs)
  rule evalIte(evalError(S:Status), _:Expr, _:Expr, _:List) => evalError(S)
  rule evalIte(evalOk(boolv(true)), T:Expr, _:Expr, Vs:List) => eval(T, Vs)
  rule evalIte(evalOk(boolv(false)), _:Expr, E:Expr, Vs:List) => eval(E, Vs)
  rule evalIte(evalOk(nullv(bool)), _:Expr, E:Expr, Vs:List) => eval(E, Vs)
  rule evalIte(evalOk(_:Value), _:Expr, _:Expr, _:List) => evalError(execution) [owise]

  syntax ArithOp ::= "aAdd" | "aSub" | "aMul"
  syntax EvalResult ::= "evalArithLeft" "(" ArithOp "," Type "," EvalResult "," Expr "," List ")" [function]
                      | "evalArithRight" "(" ArithOp "," Type "," Value "," EvalResult ")" [function]
                      | "arithValue" "(" ArithOp "," Int "," Int "," Type ")" [function]
                      | "checked32" "(" Int ")" [function]
                      | "checked64" "(" Int ")" [function]
  rule eval(add32(A:Expr, B:Expr), Vs:List) => evalArithLeft(aAdd, i32, eval(A, Vs), B, Vs)
  rule eval(sub32(A:Expr, B:Expr), Vs:List) => evalArithLeft(aSub, i32, eval(A, Vs), B, Vs)
  rule eval(mul32(A:Expr, B:Expr), Vs:List) => evalArithLeft(aMul, i32, eval(A, Vs), B, Vs)
  rule eval(add64(A:Expr, B:Expr), Vs:List) => evalArithLeft(aAdd, i64, eval(A, Vs), B, Vs)
  rule eval(sub64(A:Expr, B:Expr), Vs:List) => evalArithLeft(aSub, i64, eval(A, Vs), B, Vs)
  rule eval(mul64(A:Expr, B:Expr), Vs:List) => evalArithLeft(aMul, i64, eval(A, Vs), B, Vs)
  rule evalArithLeft(_:ArithOp, _:Type, evalError(S:Status), _:Expr, _:List) => evalError(S)
  rule evalArithLeft(O:ArithOp, T:Type, evalOk(V:Value), B:Expr, Vs:List)
    => evalArithRight(O, T, V, eval(B, Vs))
  rule evalArithRight(_:ArithOp, _:Type, _:Value, evalError(S:Status)) => evalError(S)
  rule evalArithRight(_:ArithOp, T:Type, nullv(T), evalOk(_:Value)) => evalOk(nullv(T))
  rule evalArithRight(_:ArithOp, T:Type, _:Value, evalOk(nullv(T))) => evalOk(nullv(T))
  rule evalArithRight(O:ArithOp, i32, i32v(A:Int), evalOk(i32v(B:Int))) => arithValue(O, A, B, i32)
  rule evalArithRight(O:ArithOp, i64, i64v(A:Int), evalOk(i64v(B:Int))) => arithValue(O, A, B, i64)
  rule evalArithRight(_:ArithOp, _:Type, _:Value, evalOk(_:Value)) => evalError(execution) [owise]
  rule arithValue(aAdd, A:Int, B:Int, i32) => checked32(A +Int B)
  rule arithValue(aSub, A:Int, B:Int, i32) => checked32(A -Int B)
  rule arithValue(aMul, A:Int, B:Int, i32) => checked32(A *Int B)
  rule arithValue(aAdd, A:Int, B:Int, i64) => checked64(A +Int B)
  rule arithValue(aSub, A:Int, B:Int, i64) => checked64(A -Int B)
  rule arithValue(aMul, A:Int, B:Int, i64) => checked64(A *Int B)
  rule checked32(N:Int) => evalOk(i32v(N))
    requires N >=Int -2147483648 andBool N <=Int 2147483647
  rule checked32(_:Int) => evalError(execution) [owise]
  rule checked64(N:Int) => evalOk(i64v(N))
    requires N >=Int -9223372036854775808 andBool N <=Int 9223372036854775807
  rule checked64(_:Int) => evalError(execution) [owise]

  syntax CmpOp ::= "cEq" | "cNe" | "cLt" | "cLe" | "cGt" | "cGe"
  syntax EvalResult ::= "evalCmpLeft" "(" CmpOp "," EvalResult "," Expr "," List ")" [function]
                      | "evalCmpRight" "(" CmpOp "," Value "," EvalResult ")" [function]
                      | "compareResult" "(" CmpOp "," Int ")" [function]
  syntax Int ::= "compareValues" "(" Value "," Value ")" [function]
  rule eval(eq(A:Expr, B:Expr), Vs:List) => evalCmpLeft(cEq, eval(A, Vs), B, Vs)
  rule eval(ne(A:Expr, B:Expr), Vs:List) => evalCmpLeft(cNe, eval(A, Vs), B, Vs)
  rule eval(lt(A:Expr, B:Expr), Vs:List) => evalCmpLeft(cLt, eval(A, Vs), B, Vs)
  rule eval(le(A:Expr, B:Expr), Vs:List) => evalCmpLeft(cLe, eval(A, Vs), B, Vs)
  rule eval(gt(A:Expr, B:Expr), Vs:List) => evalCmpLeft(cGt, eval(A, Vs), B, Vs)
  rule eval(ge(A:Expr, B:Expr), Vs:List) => evalCmpLeft(cGe, eval(A, Vs), B, Vs)
  rule evalCmpLeft(_:CmpOp, evalError(S:Status), _:Expr, _:List) => evalError(S)
  rule evalCmpLeft(O:CmpOp, evalOk(V:Value), B:Expr, Vs:List) => evalCmpRight(O, V, eval(B, Vs))
  rule evalCmpRight(_:CmpOp, _:Value, evalError(S:Status)) => evalError(S)
  rule evalCmpRight(_:CmpOp, nullv(_:Type), evalOk(_:Value)) => evalOk(nullv(bool))
  rule evalCmpRight(_:CmpOp, _:Value, evalOk(nullv(_:Type))) => evalOk(nullv(bool))
  rule evalCmpRight(O:CmpOp, V:Value, evalOk(W:Value)) => compareResult(O, compareValues(V, W))
    requires compareValues(V, W) =/=Int 2147483647
  rule evalCmpRight(_:CmpOp, _:Value, evalOk(_:Value)) => evalError(execution) [owise]
  rule compareValues(i32v(A:Int), i32v(B:Int)) => 0 requires A ==Int B
  rule compareValues(i32v(A:Int), i32v(B:Int)) => -1 requires A <Int B
  rule compareValues(i32v(A:Int), i32v(B:Int)) => 1 requires A >Int B
  rule compareValues(i64v(A:Int), i64v(B:Int)) => 0 requires A ==Int B
  rule compareValues(i64v(A:Int), i64v(B:Int)) => -1 requires A <Int B
  rule compareValues(i64v(A:Int), i64v(B:Int)) => 1 requires A >Int B
  rule compareValues(boolv(A:Bool), boolv(B:Bool)) => 0 requires A ==Bool B
  rule compareValues(boolv(false), boolv(true)) => -1
  rule compareValues(boolv(true), boolv(false)) => 1
  rule compareValues(_:Value, _:Value) => 2147483647 [owise]
  rule compareResult(cEq, N:Int) => evalOk(boolv(true)) requires N ==Int 0
  rule compareResult(cEq, N:Int) => evalOk(boolv(false)) requires N =/=Int 0
  rule compareResult(cNe, N:Int) => evalOk(boolv(false)) requires N ==Int 0
  rule compareResult(cNe, N:Int) => evalOk(boolv(true)) requires N =/=Int 0
  rule compareResult(cLt, N:Int) => evalOk(boolv(true)) requires N <Int 0
  rule compareResult(cLt, N:Int) => evalOk(boolv(false)) requires N >=Int 0
  rule compareResult(cLe, N:Int) => evalOk(boolv(true)) requires N <=Int 0
  rule compareResult(cLe, N:Int) => evalOk(boolv(false)) requires N >Int 0
  rule compareResult(cGt, N:Int) => evalOk(boolv(true)) requires N >Int 0
  rule compareResult(cGt, N:Int) => evalOk(boolv(false)) requires N <=Int 0
  rule compareResult(cGe, N:Int) => evalOk(boolv(true)) requires N >=Int 0
  rule compareResult(cGe, N:Int) => evalOk(boolv(false)) requires N <Int 0

  syntax EvalResult ::= "evalNot" "(" EvalResult ")" [function]
  rule eval(not(E:Expr), Vs:List) => evalNot(eval(E, Vs))
  rule evalNot(evalError(S:Status)) => evalError(S)
  rule evalNot(evalOk(nullv(bool))) => evalOk(nullv(bool))
  rule evalNot(evalOk(boolv(B:Bool))) => evalOk(boolv(notBool B))
  rule evalNot(evalOk(_:Value)) => evalError(execution) [owise]

  syntax EvalResult ::= "evalAndLeft" "(" EvalResult "," Expr "," List ")" [function]
                      | "evalAndRight" "(" Value "," EvalResult ")" [function]
                      | "evalOrLeft" "(" EvalResult "," Expr "," List ")" [function]
                      | "evalOrRight" "(" Value "," EvalResult ")" [function]
  rule eval(and(A:Expr, B:Expr), Vs:List) => evalAndLeft(eval(A, Vs), B, Vs)
  rule evalAndLeft(evalError(S:Status), _:Expr, _:List) => evalError(S)
  rule evalAndLeft(evalOk(boolv(false)), _:Expr, _:List) => evalOk(boolv(false))
  rule evalAndLeft(evalOk(V:Value), B:Expr, Vs:List) => evalAndRight(V, eval(B, Vs))
  rule evalAndRight(_:Value, evalError(S:Status)) => evalError(S)
  rule evalAndRight(_:Value, evalOk(boolv(false))) => evalOk(boolv(false))
  rule evalAndRight(boolv(true), evalOk(boolv(true))) => evalOk(boolv(true))
  rule evalAndRight(nullv(bool), evalOk(boolv(true))) => evalOk(nullv(bool))
  rule evalAndRight(boolv(true), evalOk(nullv(bool))) => evalOk(nullv(bool))
  rule evalAndRight(nullv(bool), evalOk(nullv(bool))) => evalOk(nullv(bool))
  rule evalAndRight(_:Value, evalOk(_:Value)) => evalError(execution) [owise]

  rule eval(or(A:Expr, B:Expr), Vs:List) => evalOrLeft(eval(A, Vs), B, Vs)
  rule evalOrLeft(evalError(S:Status), _:Expr, _:List) => evalError(S)
  rule evalOrLeft(evalOk(boolv(true)), _:Expr, _:List) => evalOk(boolv(true))
  rule evalOrLeft(evalOk(V:Value), B:Expr, Vs:List) => evalOrRight(V, eval(B, Vs))
  rule evalOrRight(_:Value, evalError(S:Status)) => evalError(S)
  rule evalOrRight(_:Value, evalOk(boolv(true))) => evalOk(boolv(true))
  rule evalOrRight(boolv(false), evalOk(boolv(false))) => evalOk(boolv(false))
  rule evalOrRight(nullv(bool), evalOk(boolv(false))) => evalOk(nullv(bool))
  rule evalOrRight(boolv(false), evalOk(nullv(bool))) => evalOk(nullv(bool))
  rule evalOrRight(nullv(bool), evalOk(nullv(bool))) => evalOk(nullv(bool))
  rule evalOrRight(_:Value, evalOk(_:Value)) => evalError(execution) [owise]

  syntax EvalResult ::= "evalIsNull" "(" EvalResult ")" [function]
                      | "evalIsNotNull" "(" EvalResult ")" [function]
  rule eval(isNull(E:Expr), Vs:List) => evalIsNull(eval(E, Vs))
  rule evalIsNull(evalError(S:Status)) => evalError(S)
  rule evalIsNull(evalOk(nullv(_:Type))) => evalOk(boolv(true))
  rule evalIsNull(evalOk(_:Value)) => evalOk(boolv(false))
  rule eval(isNotNull(E:Expr), Vs:List) => evalIsNotNull(eval(E, Vs))
  rule evalIsNotNull(evalError(S:Status)) => evalError(S)
  rule evalIsNotNull(evalOk(nullv(_:Type))) => evalOk(boolv(false))
  rule evalIsNotNull(evalOk(_:Value)) => evalOk(boolv(true))

  syntax String ::= "renderRows" "(" List ")" [function]
                  | "renderRowsRest" "(" List ")" [function]
                  | "renderValues" "(" List ")" [function]
                  | "renderValuesRest" "(" List ")" [function]
                  | "renderValue" "(" Value ")" [function]
                  | "renderType" "(" Type ")" [function]
  rule renderRows(.List) => "[]"
  rule renderRows(ListItem(vrow(Vs:List)) Rs:List)
    => "[[" +String renderValues(Vs) +String "]" +String renderRowsRest(Rs) +String "]"
  rule renderRowsRest(.List) => ""
  rule renderRowsRest(ListItem(vrow(Vs:List)) Rs:List)
    => ",[" +String renderValues(Vs) +String "]" +String renderRowsRest(Rs)
  rule renderValues(.List) => ""
  rule renderValues(ListItem(V:Value) Vs:List) => renderValue(V) +String renderValuesRest(Vs)
  rule renderValuesRest(.List) => ""
  rule renderValuesRest(ListItem(V:Value) Vs:List) => "," +String renderValue(V) +String renderValuesRest(Vs)
  rule renderValue(i32v(N:Int)) => "i32:" +String Int2String(N)
  rule renderValue(i64v(N:Int)) => "i64:" +String Int2String(N)
  rule renderValue(boolv(true)) => "bool:true"
  rule renderValue(boolv(false)) => "bool:false"
  rule renderValue(nullv(T:Type)) => "null:" +String renderType(T)
  rule renderType(i32) => "i32"
  rule renderType(i64) => "i64"
  rule renderType(bool) => "bool"
endmodule

module L2S1
  imports L2S1-SEMANTICS
endmodule
