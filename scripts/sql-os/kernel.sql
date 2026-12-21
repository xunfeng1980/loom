-- One event per transition. PID states are absent (0), runnable (1) or blocked (2).
-- Actions: 0 DENY, 1 BOOT, 2 CREATE, 3 YIELD, 4 BLOCK, 5 WAKE, 6 ALLOC,
-- 7 FREE, 8 WRITE, 9 READ, 10 EXIT, 11 HALT, 12 TICK.

CREATE FUNCTION os_process(prev BIGINT, id BIGINT, pid BIGINT, action BIGINT) AS CASE
    WHEN id<>pid THEN prev
    WHEN action=2 OR action=5 THEN 1
    WHEN action=4 THEN 2
    WHEN action=10 THEN 0
    ELSE prev END USING LOOM;

-- EXIT becomes a local FREE on each owned slot.
CREATE FUNCTION os_effect(id BIGINT, holder BIGINT, slot_id BIGINT, pid BIGINT, action BIGINT) AS CASE
    WHEN action=10 AND holder=pid THEN 7
    WHEN id=slot_id THEN action
    ELSE 0 END USING LOOM;

CREATE FUNCTION os_owner(prev BIGINT, effect BIGINT, pid BIGINT) AS CASE
    WHEN effect=6 THEN pid
    WHEN effect=7 THEN 0
    ELSE prev END USING LOOM;

CREATE FUNCTION os_word(prev BIGINT, effect BIGINT, arg BIGINT) AS CASE
    WHEN effect=6 OR effect=7 THEN 0
    WHEN effect=8 THEN arg
    ELSE prev END USING LOOM;

CREATE FUNCTION os_pick(a BIGINT, sa BIGINT, b BIGINT, sb BIGINT, c BIGINT, sc BIGINT) AS CASE
    WHEN sa=1 THEN a WHEN sb=1 THEN b WHEN sc=1 THEN c
    ELSE 0 END USING LOOM;

-- Reject extra fields. Missing or invalid IDs resolve to a sentinel outside
-- both the PID range and the process state range, never to a free resource.
SELECT os_mode, running_pid, p1, p2, p3, owner1, word1, owner2, word2, pid, slot_id, arg,
       CASE WHEN arg<>0 AND op<>8 THEN 0
            WHEN op>=6 AND op<=9 THEN op
            WHEN slot_id=0 THEN op ELSE 0 END AS request,
       CASE WHEN pid=1 THEN p1 WHEN pid=2 THEN p2 WHEN pid=3 THEN p3 ELSE 4 END AS target_state,
       CASE WHEN slot_id=1 THEN owner1 WHEN slot_id=2 THEN owner2 ELSE 4 END AS holder
FROM step;

-- Separate requests for PID zero, requests targeting a process, and calls
-- that only the running process may issue.
SELECT os_mode, running_pid, p1, p2, p3, owner1, word1, owner2, word2, pid, slot_id, arg,
       CASE WHEN request=1 THEN 1
            WHEN request=11 AND p1=0 AND p2=0 AND p3=0 THEN 11
            WHEN request=12 AND running_pid<>0 THEN 12 ELSE 0 END AS system_call,
       CASE WHEN request=2 AND target_state=0 THEN 2
            WHEN request=5 AND target_state=2 THEN 5 ELSE 0 END AS target_call,
       CASE WHEN request=3 OR request=4 OR request=10 THEN request
            WHEN request=6 AND holder=0 THEN 6
            WHEN request>=7 AND request<=9 AND holder=pid THEN request ELSE 0 END AS current_call
FROM step;

-- All subsequent writes depend only on the authorized action.
SELECT os_mode, running_pid, p1, p2, p3, owner1, word1, owner2, word2, pid, slot_id, arg,
       CASE WHEN os_mode=0 AND pid=0 AND system_call=1 THEN 1
            WHEN os_mode<>1 OR system_call=1 THEN 0
            WHEN pid=0 THEN system_call
            WHEN pid=running_pid AND current_call<>0 THEN current_call
            ELSE target_call END AS action
FROM step;

SELECT CASE WHEN action=1 THEN 1 WHEN action=11 THEN 2 ELSE os_mode END AS next_mode,
       running_pid,
       os_process(p1,1,pid,action) AS p1,
       os_process(p2,2,pid,action) AS p2,
       os_process(p3,3,pid,action) AS p3,
       owner1, word1, owner2, word2, pid, arg, action,
       os_effect(1,owner1,slot_id,pid,action) AS effect1,
       os_effect(2,owner2,slot_id,pid,action) AS effect2
FROM step;

-- Pick from the updated process table, trying the outgoing PID last.
SELECT next_mode, running_pid, p1, p2, p3,
       os_owner(owner1,effect1,pid) AS owner1, os_word(word1,effect1,arg) AS word1,
       os_owner(owner2,effect2,pid) AS owner2, os_word(word2,effect2,arg) AS word2,
       action, pid,
       CASE WHEN effect1=9 THEN word1 WHEN effect2=9 THEN word2 ELSE 0 END AS result,
       os_pick(2,p2,3,p3,1,p1) AS after1,
       os_pick(3,p3,1,p1,2,p2) AS after2,
       os_pick(1,p1,2,p2,3,p3) AS after3
FROM step;

SELECT next_mode,
       CASE WHEN running_pid=0 AND (action=2 OR action=5) THEN pid
            WHEN action<>3 AND action<>4 AND action<>10 AND action<>12 THEN running_pid
            WHEN running_pid=1 THEN after1 WHEN running_pid=2 THEN after2 ELSE after3 END AS next_pid,
       p1, p2, p3, owner1, word1, owner2, word2, action, result
FROM step;
