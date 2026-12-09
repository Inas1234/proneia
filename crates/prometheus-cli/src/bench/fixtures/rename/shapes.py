from geometry import calc_area


def total_area(items):
    return sum(calc_area(shape, size) for shape, size in items)
