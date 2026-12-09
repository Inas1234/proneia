"""Snake game logic, no GUI. A game is a plain dict; directions are 'up', 'down', 'left', 'right'."""


def new_game(width, height):
    """Return a new game: snake of length 1 at the centre cell (width // 2, height // 2),
    heading 'right', with keys 'width', 'height', 'snake' (list of (x, y), head first),
    'direction', 'food' ((x, y) not on the snake), 'score' (0) and 'alive' (True)."""
    raise NotImplementedError


def turn(game, direction):
    """Change heading to direction. Turning straight back onto the neck is ignored
    (only matters when the snake is longer than 1)."""
    raise NotImplementedError


def step(game):
    """Advance one tick. Head moves one cell in the current direction. If it lands on
    the food, the snake grows, score += 1 and new food is placed on a free cell.
    Otherwise the tail cell is dropped. Leaving the board or hitting the snake's own
    body sets alive to False. Does nothing once the game is over."""
    raise NotImplementedError
