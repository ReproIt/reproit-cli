// Broker app for the broker golden test. POST /orders/:id publishes an order event to the
// broker that BROKER names, then prices the order. Order 7 has no price, so pricing throws.
// Each message carries the op ID in a `reproit-op` header, so overlapping requests stay apart.
import express from 'express';
import { expressErrors, expressMiddleware, tagSql } from '@reproit/node';

const ORDERS = { 7: { item: 'lamp', price_cents: null }, 8: { item: 'desk', price_cents: 4900 } };

async function connect(broker) {
  if (broker === 'nats') {
    const { connect: natsConnect, headers } = await import('@nats-io/transport-node');
    const { jetstream } = await import('@nats-io/jetstream');
    const nc = await natsConnect({ servers: process.env.NATS_URL });
    const js = jetstream(nc);
    return async (id, body) => {
      const h = headers();
      h.set('order-id', id);
      h.set('reproit-op', tagSql(''));
      nc.publish('audit.orders', body, { headers: h });
      await js.publish('orders.created', body, { headers: h });
    };
  }
  if (broker === 'amqp') {
    const amqp = await import('amqplib');
    const conn = await amqp.connect(process.env.AMQP_URL);
    const channel = await conn.createConfirmChannel();
    await channel.assertQueue('orders', { durable: true });
    return async (id, body) => {
      channel.sendToQueue('orders', Buffer.from(body), { headers: { 'order-id': id, 'reproit-op': tagSql('') } });
      await channel.waitForConfirms();
    };
  }
  const { Kafka, logLevel } = await import('kafkajs');
  const kafka = new Kafka({ clientId: 'shop', brokers: [process.env.KAFKA_BROKERS],
    logLevel: logLevel.NOTHING, retry: { retries: 1 } });
  const producer = kafka.producer({ allowAutoTopicCreation: false });
  await producer.connect();
  return async (id, body) => {
    await producer.send({ topic: 'orders', messages: [{ key: id, value: body,
      headers: { 'order-id': id, 'reproit-op': tagSql('') } }] });
  };
}

const publish = await connect(process.env.BROKER);
const app = express();
app.use(expressMiddleware());
app.post('/orders/:id', async (req, res) => {
  const order = ORDERS[req.params.id];
  await publish(req.params.id, JSON.stringify({ order: req.params.id, item: order.item }));
  const cents = order.price_cents.toFixed(0);
  res.json({ id: req.params.id, cents });
});
app.use(expressErrors());
app.listen(Number(process.env.PORT), '127.0.0.1');
