import sys

import snake


def fail(msg):
    sys.exit(msg)


try:
    g = snake.new_game(10, 8)
    if g["snake"] != [(5, 4)] or g["direction"] != "right" or g["score"] != 0 or g["alive"] is not True:
        fail(f"new_game wrong: {g}")
    if g["food"] in g["snake"] or g["food"] is None:
        fail("food must be on a free cell")
    g["food"] = (0, 0)

    snake.step(g)
    if g["snake"] != [(6, 4)]:
        fail(f"step should move right to (6, 4), got {g['snake']}")

    snake.turn(g, "down")
    snake.step(g)
    if g["snake"] != [(6, 5)]:
        fail(f"after turn down expected (6, 5), got {g['snake']}")

    g["food"] = (6, 6)
    snake.step(g)
    if g["score"] != 1 or g["snake"] != [(6, 6), (6, 5)]:
        fail(f"eating should grow: score={g['score']} snake={g['snake']}")
    if g["food"] in g["snake"]:
        fail("new food placed on the snake")

    snake.turn(g, "up")
    if g["direction"] != "down":
        fail("reversing onto the neck must be ignored")

    h = snake.new_game(4, 4)
    h["food"] = (0, 0)
    for _ in range(5):
        snake.step(h)
    if h["alive"]:
        fail("running off the board should end the game")
    before = list(h["snake"])
    snake.step(h)
    if h["snake"] != before:
        fail("step after game over must do nothing")

    s = snake.new_game(10, 10)
    s["snake"] = [(3, 3), (3, 4), (4, 4), (4, 3), (4, 2)]
    s["direction"] = "up"
    s["food"] = (9, 9)
    snake.turn(s, "right")
    snake.step(s)
    if s["alive"]:
        fail("hitting own body should end the game")
except NotImplementedError:
    fail("not implemented yet")
