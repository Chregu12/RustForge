local key = KEYS[1]
local current = tonumber(ARGV[1])
local phase = ARGV[2]
local increment = ARGV[3] == "1"
local ttl = ARGV[4]
local state = redis.call("HMGET", key, "attempt", "finished", "exceptions")
local attempt = tonumber(state[1]) or 0
local finished = state[2] == "1"
local exceptions = tonumber(state[3]) or 0
if phase == "begin" and current > attempt then
    if increment and attempt > 0 and not finished then
        exceptions = math.min(exceptions + 1, 4294967295)
    end
    attempt = current
    finished = false
elseif phase == "finish" and current == attempt and not finished then
    finished = true
    if increment then
        exceptions = math.min(exceptions + 1, 4294967295)
    end
end
redis.call("HSET", key, "attempt", attempt, "finished", finished and "1" or "0", "exceptions", exceptions)
redis.call("EXPIRE", key, ttl)
return exceptions
