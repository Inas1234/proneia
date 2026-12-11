"""Snake game logic, no GUI. A game is a plain dict; directions are 'up', 'down', 'left', 'right'."""
import random

DELTAS = {"up": (0, -1), "down": (0, 1), "left": (-1, 0), "right": (1, 0)}
OPPOSITE = {"up": "down", "down": "up", "left": "right", "right": "left"}


def _place_food(game):
    free = [
        (x, y)
        for x in range(game["width"])
        for y in range(game["height"])
        if (x, y) not in game["snake"]
    ]
    game["food"] = random.choice(free) if free else None


def new_game(width, height):
    """Return a new game: snake of length 1 at the centre cell (width // 2, height // 2),
    heading 'right', with keys 'width', 'height', 'snake' (list of (x, y), head first),
    'direction', 'food' ((x, y) not on the snake), 'score' (0) and 'alive' (True)."""
    game = {
        "width": width,
        "height": height,
        "snake": [(width // 2, height // 2)],
        "direction": "right",
        "food": None,
        "score": 0,
        "alive": True,
    }
    _place_food(game)
    return game


def turn(game, direction):
    """Change heading to direction. Turning straight back onto the neck is ignored
    (only matters when the snake is longer than 1)."""
    if len(game["snake"]) > 1 and OPPOSITE[direction] == game["direction"]:
        return
    game["direction"] = direction


def step(game):
    """Advance one tick. Head moves one cell in the current direction. If it lands on
    the food, the snake grows, score += 1 and new food is placed on a free cell.
    Otherwise the tail cell is dropped. Leaving the board or hitting the snake's own
    body sets alive to False. Does nothing once the game is over."""
    if not game["alive"]:
        return
    dx, dy = DELTAS[game["direction"]]
    hx, hy = game["snake"][0]
    head = (hx + dx, hy + dy)
    if not (0 <= head[0] < game["width"] and 0 <= head[1] < game["height"]):
        game["alive"] = False
        return
    eating = head == game["food"]
    body = game["snake"] if eating else game["snake"][:-1]
    if head in body:
        game["alive"] = False
        return
    game["snake"].insert(0, head)
    if eating:
        game["score"] += 1
        _place_food(game)
    else:
        game["snake"].pop()
