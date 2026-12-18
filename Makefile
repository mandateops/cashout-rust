# The commands below run the example with Docker Compose.
COMPOSE := docker compose -f deployments/compose.yaml
TEST_COMPOSE := docker compose -f deployments/compose.test.yaml -p cashout-test

.PHONY: up down test

up:
	$(COMPOSE) up --build

down:
	$(COMPOSE) down -v

test:
	$(TEST_COMPOSE) run --rm test; status=$$?; $(TEST_COMPOSE) down -v; exit $$status
