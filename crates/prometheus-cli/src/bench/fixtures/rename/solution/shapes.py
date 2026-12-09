from geometry import area


def total_area(items):
    return sum(area(shape, size) for shape, size in items)
